/* SPDX-License-Identifier: GPL-2.0 */
#ifndef __INTF_H
#define __INTF_H

#define MAX_COMM_LEN 16
#define MAX_CPUS 1024

enum llm_stat_idx {
	LLM_STAT_ENQ_USER = 0,
	LLM_STAT_ENQ_DIRECT,
	LLM_STAT_ENQ_OVERFLOW,
	LLM_STAT_DSP_LLM,
	LLM_STAT_DSP_FALLBACK,
	LLM_STAT_NR,
};

#ifndef __VMLINUX_H__
typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;
typedef signed char s8;
typedef signed short s16;
typedef signed int s32;
typedef signed long long s64;
typedef int pid_t;
#endif /* __VMLINUX_H__ */

/*
 * Sent from kernel to userspace via ring buffer when a task is enqueued.
 */
struct task_event {
	s32 pid;
	s32 tgid;
	char comm[MAX_COMM_LEN];
	s32 prev_cpu;
	u64 weight;
	u64 flags;
	u64 enqueue_ts_ns;
};

/*
 * Sent from userspace to kernel via BPF hashmap with scheduling decisions.
 * Key is the PID (u32).
 */
struct sched_decision {
	s32 target_cpu;
	u64 slice_ns;
};

#endif /* __INTF_H */
