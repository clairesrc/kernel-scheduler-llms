use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use libbpf_rs::{MapCore, OpenObject, RingBufferBuilder};
use log::{debug, info, warn};
use scx_utils::libbpf_clap_opts::LibbpfOpts;
use scx_utils::{scx_ops_attach, scx_ops_load, scx_ops_open, uei_exited, uei_report};
use scx_utils::UserExitInfo;

use crate::bpf_intf::*;
use crate::bpf_skel::*;
use crate::llm::{CpuInfo, LlmClient, TaskInfo};

pub struct Scheduler<'a> {
    skel: BpfSkel<'a>,
    struct_ops: Option<libbpf_rs::Link>,
    llm: LlmClient,
    batch_window: Duration,
    num_cpus: u32,
}

impl<'a> Scheduler<'a> {
    pub fn init(
        open_object: &'a mut MaybeUninit<OpenObject>,
        llm_url: &str,
        model: &str,
        batch_window_ms: u64,
        llm_timeout_ms: u64,
        verbose: bool,
    ) -> Result<Self> {
        scx_utils::try_set_rlimit_infinity();

        let num_cpus = libbpf_rs::num_possible_cpus()
            .context("failed to get CPU count")? as u32;

        info!("scx_llm initializing with {} CPUs", num_cpus);

        // Open BPF program
        let mut skel_builder = BpfSkelBuilder::default();
        skel_builder.obj_builder.debug(verbose);
        let open_opts = LibbpfOpts::default();
        let mut skel = scx_ops_open!(skel_builder, open_object, llm_ops, open_opts.into_bpf_open_opts())?;

        // Set rodata before load
        let rodata = skel.maps.rodata_data.as_mut().unwrap();
        rodata.daemon_pid = std::process::id();
        rodata.num_possible_cpus = num_cpus;
        rodata.fallback_timeout_ns = llm_timeout_ms * 1_000_000;

        info!(
            "daemon_pid={}, num_cpus={}, fallback_timeout={}ms",
            rodata.daemon_pid, num_cpus, llm_timeout_ms
        );

        // Load BPF program
        let mut skel = scx_ops_load!(skel, llm_ops, uei)?;

        // Attach scheduler
        let struct_ops = Some(scx_ops_attach!(skel, llm_ops)?);
        info!("scx_llm scheduler attached");

        let llm = LlmClient::new(
            llm_url,
            model,
            Duration::from_millis(llm_timeout_ms),
            num_cpus,
        )?;

        Ok(Self {
            skel,
            struct_ops,
            llm,
            batch_window: Duration::from_millis(batch_window_ms),
            num_cpus,
        })
    }

    pub fn run(&mut self, shutdown: Arc<AtomicBool>) -> Result<UserExitInfo> {
        let mut pending_tasks: Vec<TaskInfo> = Vec::new();
        let mut batch_start = Instant::now();

        // Build CPU info (static for the session)
        let cpus: Vec<CpuInfo> = (0..self.num_cpus).map(|id| CpuInfo { id }).collect();

        info!("entering main scheduling loop");

        let ring = {
            let mut builder = RingBufferBuilder::new();
            let pending_ptr = &mut pending_tasks as *mut Vec<TaskInfo>;

            builder.add(&self.skel.maps.events, move |data: &[u8]| {
                if data.len() >= std::mem::size_of::<task_event>() {
                    let evt = unsafe { &*(data.as_ptr() as *const task_event) };
                    let name = evt
                        .comm
                        .iter()
                        .take_while(|&&c| c != 0)
                        .map(|&c| c as u8 as char)
                        .collect::<String>();

                    // SAFETY: we only access this from the same thread
                    // that calls ring.poll()
                    unsafe {
                        (*pending_ptr).push(TaskInfo {
                            pid: evt.pid,
                            name,
                            prev_cpu: evt.prev_cpu,
                            weight: evt.weight,
                        });
                    }
                }
                0
            })?;
            builder.build()?
        };

        while !shutdown.load(Ordering::Relaxed) && !uei_exited!(&self.skel, uei) {
            // Poll ring buffer (non-blocking, 10ms timeout)
            let _ = ring.poll(Duration::from_millis(10));

            // Check if batch window has elapsed or we have enough tasks
            let elapsed = batch_start.elapsed();
            if !pending_tasks.is_empty()
                && (elapsed >= self.batch_window || pending_tasks.len() >= 32)
            {
                let batch: Vec<TaskInfo> = pending_tasks.drain(..).collect();
                let batch_size = batch.len();

                debug!("processing batch of {} tasks", batch_size);

                // Call LLM or use fallback
                let decisions = match self.llm.schedule_tasks(&batch, &cpus) {
                    Ok(d) => {
                        info!("LLM dispatched {} tasks", d.len());
                        d
                    }
                    Err(e) => {
                        warn!("LLM failed: {}, using fallback", e);
                        self.llm.fallback_decisions(&batch)
                    }
                };

                // Write decisions to BPF hashmap
                for (pid, decision) in &decisions {
                    let key = pid.to_ne_bytes();
                    let value = unsafe {
                        std::slice::from_raw_parts(
                            decision as *const sched_decision as *const u8,
                            std::mem::size_of::<sched_decision>(),
                        )
                    };
                    if let Err(e) = self.skel.maps.decisions.update(
                        &key,
                        value,
                        libbpf_rs::MapFlags::ANY,
                    ) {
                        debug!("failed to write decision for pid {}: {}", pid, e);
                    }
                }

                batch_start = Instant::now();
            } else if pending_tasks.is_empty() {
                batch_start = Instant::now();
            }
        }

        info!("shutting down scheduler");
        let _ = self.struct_ops.take();
        uei_report!(&self.skel, uei)
    }
}

impl Drop for Scheduler<'_> {
    fn drop(&mut self) {
        info!("scx_llm scheduler detaching");
    }
}
