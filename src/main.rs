mod bpf_skel;
pub use bpf_skel::*;
pub mod bpf_intf;
pub use bpf_intf::*;

mod llm;
mod scheduler;

use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use log::info;

#[derive(Debug, Parser)]
#[command(name = "scx_llm", about = "LLM-based sched_ext CPU scheduler")]
struct Opts {
    /// Ollama API base URL
    #[clap(long, default_value = "http://192.168.50.153:11434")]
    llm_url: String,

    /// LLM model name
    #[clap(long, default_value = "ministral-3:8b")]
    model: String,

    /// Batch collection window in milliseconds
    #[clap(long, default_value = "5")]
    batch_window_ms: u64,

    /// LLM HTTP timeout in milliseconds
    #[clap(long, default_value = "10000")]
    timeout_ms: u64,

    /// Enable verbose output
    #[clap(short, long)]
    verbose: bool,
}

fn main() -> Result<()> {
    let opts = Opts::parse();

    let loglevel = if opts.verbose {
        simplelog::LevelFilter::Debug
    } else {
        simplelog::LevelFilter::Info
    };

    let mut lcfg = simplelog::ConfigBuilder::new();
    lcfg.set_time_level(simplelog::LevelFilter::Error)
        .set_location_level(simplelog::LevelFilter::Off)
        .set_target_level(simplelog::LevelFilter::Off)
        .set_thread_level(simplelog::LevelFilter::Off);
    simplelog::TermLogger::init(
        loglevel,
        lcfg.build(),
        simplelog::TerminalMode::Stderr,
        simplelog::ColorChoice::Auto,
    )?;

    info!(
        "scx_llm starting (llm_url={}, model={}, batch={}ms, timeout={}ms)",
        opts.llm_url, opts.model, opts.batch_window_ms, opts.timeout_ms
    );

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_clone = shutdown.clone();
    ctrlc::set_handler(move || {
        shutdown_clone.store(true, Ordering::Relaxed);
    })
    .context("error setting Ctrl-C handler")?;

    let mut open_object = MaybeUninit::uninit();
    loop {
        let mut sched = scheduler::Scheduler::init(
            &mut open_object,
            &opts.llm_url,
            &opts.model,
            opts.batch_window_ms,
            opts.timeout_ms,
            opts.verbose,
        )?;

        if !sched.run(shutdown.clone())?.should_restart() {
            break;
        }
    }

    Ok(())
}
