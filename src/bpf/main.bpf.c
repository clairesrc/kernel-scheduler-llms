/* SPDX-License-Identifier: GPL-2.0 */
/*
 * scx_llm - LLM-based sched_ext CPU scheduler
 *
 * Tasks are enqueued to a holding DSQ and events sent to userspace via ring
 * buffer. A userspace daemon queries an LLM for placement decisions and writes
 * them to a BPF hashmap. The dispatch callback reads the hashmap to place tasks
 * on target CPUs. Bypass and fallback paths keep the system alive without the
 * LLM.
 */
#include <scx/common.bpf.h>
#include "intf.h"

#define HOLDING_DSQ 0x4C4C4D5F484F4C44ULL
#define FALLBACK_SLICE_NS (5ULL * 1000 * 1000) /* 5ms */

char _license[] SEC("license") = "GPL";

UEI_DEFINE(uei);

/* ── rodata: set by userspace before load ────────────────────────── */

const volatile u32 daemon_pid = 0;
const volatile u32 num_possible_cpus = 1;
const volatile u64 fallback_timeout_ns = 30000000; /* 30ms */

/* ── statistics ──────────────────────────────────────────────────── */

u64 stats[LLM_STAT_NR];

/* ── maps ────────────────────────────────────────────────────────── */

/* Kernel → userspace: task enqueue events */
struct {
	__uint(type, BPF_MAP_TYPE_RINGBUF);
	__uint(max_entries, 256 * 1024); /* 256 KB */
} events SEC(".maps");

/* Userspace → kernel: scheduling decisions keyed by PID */
struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 4096);
	__type(key, u32);
	__type(value, struct sched_decision);
} decisions SEC(".maps");

/* ── helpers ─────────────────────────────────────────────────────── */

static inline bool is_bypass_task(const struct task_struct *p)
{
	/* Scheduler daemon (all threads) must never wait for itself.
	 * In BPF, p->pid is the TID; p->tgid is the process ID.
	 * Reqwest spawns HTTP worker threads that share the daemon's tgid. */
	if (p->tgid == daemon_pid)
		return true;

	/* Per-CPU / migration-disabled tasks: kernel decides placement */
	if (p->nr_cpus_allowed == 1 || is_migration_disabled(p))
		return true;

	/* Kernel threads: fast-path */
	if (p->flags & PF_KTHREAD)
		return true;

	return false;
}

/* ── ops.select_cpu ──────────────────────────────────────────────── */

s32 BPF_STRUCT_OPS(llm_select_cpu, struct task_struct *p,
		   s32 prev_cpu, u64 wake_flags)
{
	bool is_idle = false;
	s32 cpu;

	if (is_bypass_task(p)) {
		cpu = scx_bpf_select_cpu_dfl(p, prev_cpu, wake_flags,
					     &is_idle);
		if (is_idle) {
			scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, SCX_SLICE_DFL,
					   0);
			__sync_fetch_and_add(&stats[LLM_STAT_ENQ_DIRECT], 1);
		}
		return cpu;
	}

	return prev_cpu;
}

/* ── ops.enqueue ─────────────────────────────────────────────────── */

void BPF_STRUCT_OPS(llm_enqueue, struct task_struct *p, u64 enq_flags)
{
	u32 pid = p->pid;
	struct task_event *evt;

	/* Bypass tasks already dispatched in select_cpu go through the
	 * normal path; any that didn't get directly dispatched land here.
	 */
	if (is_bypass_task(p)) {
		scx_bpf_dsq_insert(p, SCX_DSQ_GLOBAL, SCX_SLICE_DFL,
				   enq_flags);
		__sync_fetch_and_add(&stats[LLM_STAT_ENQ_DIRECT], 1);
		return;
	}

	/* Check if we already have a decision from a previous LLM call */
	struct sched_decision *dec = bpf_map_lookup_elem(&decisions, &pid);
	if (dec) {
		s32 cpu = dec->target_cpu;
		u64 slice = dec->slice_ns;

		bpf_map_delete_elem(&decisions, &pid);

		if (cpu >= 0 && cpu < num_possible_cpus)
			scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL_ON | cpu, slice,
					   enq_flags);
		else
			scx_bpf_dsq_insert(p, SCX_DSQ_GLOBAL,
					   FALLBACK_SLICE_NS, enq_flags);

		__sync_fetch_and_add(&stats[LLM_STAT_DSP_LLM], 1);
		return;
	}

	/* Send event to userspace */
	evt = bpf_ringbuf_reserve(&events, sizeof(*evt), 0);
	if (evt) {
		evt->pid = pid;
		evt->tgid = p->tgid;
		bpf_probe_read_kernel_str(evt->comm, sizeof(evt->comm),
					  p->comm);
		evt->prev_cpu = scx_bpf_task_cpu(p);
		evt->weight = p->scx.weight;
		evt->flags = enq_flags;
		evt->enqueue_ts_ns = bpf_ktime_get_ns();
		bpf_ringbuf_submit(evt, 0);

		__sync_fetch_and_add(&stats[LLM_STAT_ENQ_USER], 1);
	} else {
		/* Ring buffer full → bypass LLM entirely */
		scx_bpf_dsq_insert(p, SCX_DSQ_GLOBAL, FALLBACK_SLICE_NS,
				   enq_flags);
		__sync_fetch_and_add(&stats[LLM_STAT_ENQ_OVERFLOW], 1);
		return;
	}

	/* Park task on the holding DSQ to await LLM decision */
	scx_bpf_dsq_insert(p, HOLDING_DSQ, SCX_SLICE_DFL, enq_flags);
}

/* ── ops.dispatch ────────────────────────────────────────────────── */

void BPF_STRUCT_OPS(llm_dispatch, s32 cpu, struct task_struct *prev)
{
	struct task_struct *p;
	bool dispatched = false;

	/*
	 * Iterate the holding DSQ looking for tasks that have LLM decisions
	 * targeting this CPU. Also dispatch tasks whose decisions target
	 * other CPUs (and kick those CPUs).
	 */
	bpf_for_each(scx_dsq, p, HOLDING_DSQ, 0) {
		u32 pid = p->pid;
		struct sched_decision *dec;

		dec = bpf_map_lookup_elem(&decisions, &pid);
		if (!dec)
			continue;

		s32 target = dec->target_cpu;
		u64 slice = dec->slice_ns;

		bpf_map_delete_elem(&decisions, &pid);

		if (target >= 0 && target < num_possible_cpus) {
			scx_bpf_dsq_move_set_slice(BPF_FOR_EACH_ITER, slice);
			scx_bpf_dsq_move(BPF_FOR_EACH_ITER, p,
					 SCX_DSQ_LOCAL_ON | target, 0);
		} else {
			scx_bpf_dsq_move_set_slice(BPF_FOR_EACH_ITER,
						   FALLBACK_SLICE_NS);
			scx_bpf_dsq_move(BPF_FOR_EACH_ITER, p,
					 SCX_DSQ_GLOBAL, 0);
		}

		__sync_fetch_and_add(&stats[LLM_STAT_DSP_LLM], 1);

		if (target == cpu) {
			dispatched = true;
			break;
		}

		/* Kick the target CPU so it picks up the task */
		if (target >= 0 && target < num_possible_cpus)
			scx_bpf_kick_cpu(target, SCX_KICK_IDLE);
	}

	if (dispatched)
		return;

	/*
	 * Fallback: if no LLM decision matched this CPU, just consume
	 * any task from the holding DSQ. This keeps the system alive
	 * when the LLM is slow or unavailable.
	 */
	if (scx_bpf_dsq_move_to_local(HOLDING_DSQ))
		__sync_fetch_and_add(&stats[LLM_STAT_DSP_FALLBACK], 1);
}

/* ── ops.init ────────────────────────────────────────────────────── */

s32 BPF_STRUCT_OPS_SLEEPABLE(llm_init)
{
	return scx_bpf_create_dsq(HOLDING_DSQ, -1);
}

/* ── ops.exit ────────────────────────────────────────────────────── */

void BPF_STRUCT_OPS(llm_exit, struct scx_exit_info *ei)
{
	UEI_RECORD(uei, ei);
}

/* ── struct_ops definition ───────────────────────────────────────── */

SCX_OPS_DEFINE(llm_ops,
	       .select_cpu	= (void *)llm_select_cpu,
	       .enqueue		= (void *)llm_enqueue,
	       .dispatch	= (void *)llm_dispatch,
	       .init		= (void *)llm_init,
	       .exit		= (void *)llm_exit,
	       .flags		= SCX_OPS_ENQ_LAST | SCX_OPS_KEEP_BUILTIN_IDLE,
	       .timeout_ms	= 30000,
	       .name		= "llm");
