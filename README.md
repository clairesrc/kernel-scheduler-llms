# scx_llm

> "What if we replaced the Linux kernel's CPU scheduler with ChatGPT?"
>
> — Nobody sane, until now

**scx_llm** is a [sched_ext](https://github.com/sched-ext/scx) BPF CPU scheduler for Linux that delegates all scheduling decisions to a large language model. Every time your system needs to decide which task runs on which CPU, it asks an LLM.

This is, to our knowledge, the world's slowest CPU scheduler. It works.

---

## How It Works

```
Your kernel is trying to run `ls`
         |
         v
BPF scheduler: "idk, let me ask the AI"
         |
         v
POST /v1/chat/completions
"You are a Linux CPU scheduler. Here are 32 processes that need CPU time.
 Please assign each one a CPU core and a time slice. Thanks!"
         |
         v
LLM thinks for 15 seconds
         |
         v
[{"pid": 1234, "cpu": 2, "slice_ms": 8}, ...]
         |
         v
`ls` finally runs
```

The BPF side uses a **holding DSQ** (a kernel queue) where tasks sit and wait, existentially, while an AI ponders their fate. If the AI takes too long, the fallback path just shoves them onto whatever CPU is free, like a normal scheduler would have done 30 seconds ago.

---

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│ Kernel: BPF sched_ext (main.bpf.c)                         │
│                                                             │
│  enqueue() ──► ring buffer ──────────────────────────────┐  │
│                                                          │  │
│  dispatch() ◄── hashmap ◄────────────────────────────┐  │  │
│       │                                              │  │  │
│       └── holding DSQ (tasks await their LLM fate)  │  │  │
│       └── fallback: "screw it, pick something"      │  │  │
└──────────────────────────────────────────────────────┼──┼──┘
                        ▲ decisions                    │  │
                        │           task events ───────┘  │
┌───────────────────────┼─────────────────────────────────────┐
│ Userspace Daemon (Rust)                                     │
│                                                             │
│  Poll ring buffer → batch tasks (5ms window)               │
│  → Ask AI very nicely                                       │
│  → Parse JSON (strip markdown fences, we beg you LLM)      │
│  → Write decisions to BPF hashmap                          │
└─────────────────────────────────────────────────────────────┘
         │ HTTP POST (please respond in JSON)
         v
┌─────────────────────────────────────────────────────────────┐
│ Ollama (your GPU, crying)                                   │
│ Model: ministral-3:8b (or whatever)                        │
└─────────────────────────────────────────────────────────────┘
```

---

## Performance

| Scheduler | Scheduling latency |
|-----------|-------------------|
| CFS (Linux default) | ~10 microseconds |
| scx_simple | ~100 microseconds |
| **scx_llm** | **5,000–30,000 milliseconds** |

scx_llm achieves approximately **1,000,000x** worse latency than the Linux default scheduler. This is a significant engineering achievement.

The system remains functional because:
1. The BPF watchdog timer will panic and revert to CFS if the daemon freezes for 30 seconds
2. A fallback dispatch path exists for when the AI doesn't respond fast enough
3. Linux is remarkably tolerant of abuse

---

## Requirements

- Linux kernel 6.12+ with `CONFIG_SCHED_CLASS_EXT=y`
- An Ollama instance with enough VRAM to be embarrassingly slow
- A high tolerance for scheduling latency
- No real-time workloads

---

## Usage

```bash
nix develop
cargo build
sudo ./target/debug/scx_llm \
  --llm-url http://your-ollama:11434 \
  --model ministral-3:8b \
  --timeout-ms 30000 \
  -v
```

Your system will immediately become noticeably worse. To restore sanity:

```bash
pkill scx_llm
# kernel auto-reverts to CFS on daemon exit
```

---

## Integration Test

The test suite includes a NixOS VM that:

1. Boots a 4-core VM
2. Connects to your real Ollama instance over SLIRP networking (requires `--option sandbox false` because nix's sandbox quite reasonably doesn't want to do this)
3. Loads the scheduler and runs `dd if=/dev/urandom` four times in parallel
4. Waits 120 seconds for "several LLM round-trips on a single 3090"
5. Checks that the system didn't die

```bash
nix build --option sandbox false .#checks.x86_64-linux.integration
```

This is the only integration test in the world that has a 2-minute sleep in it for the express purpose of waiting for AI inference.

---

## Safety

Several mechanisms prevent this from being a complete disaster:

- **Daemon bypass**: The scheduler daemon itself never goes through the LLM path, preventing a delightful deadlock where the AI is waiting to be scheduled in order to schedule the AI
- **Kernel thread bypass**: Kernel threads skip the AI, because asking an LLM to schedule `kworker/3:1` is where we drew the line
- **Ring buffer overflow**: If tasks queue up faster than the AI can respond (they will), they fall back to a normal dispatch path
- **30-second BPF watchdog**: If the daemon completely freezes, the kernel panics the scheduler and CFS takes over. Your system survives. Your uptime does not.

---

## FAQ

**Why?**

Why not.

**Is this production ready?**

No.

**Will it make my system faster?**

It will make your system approximately 1,000,000 times slower at the scheduler level. Whether you consider this "faster" is a philosophical question.

**What does the LLM actually do well here?**

The system prompt asks it to balance load across CPUs and prefer `prev_cpu` for cache affinity. It is unclear whether it actually does this better than CFS. It is very clear that it does it slower.

**My workload needs real-time scheduling guarantees.**

Please close this tab.

**The LLM keeps returning markdown fences around its JSON.**

We know. We strip them. We've asked nicely in the system prompt. The LLM does what it wants.

---

## License

GPL-2.0 (required for sched_ext BPF programs)

This project is dedicated to everyone who has ever looked at a working system and thought "but what if an AI was in charge of it."
