# strapon

A local coding agent written in Rust, with a Pi-inspired terminal interface and daemon-owned sessions.

Implementation is underway following three Claude Fable Max cold reads and follow-up verification of the [plan](docs/implementation-plan.md). See the [review history](docs/reviews/README.md) and [implementation progress](docs/progress.md).

The current development build connects a foreground daemon to an existing Qwen-compatible endpoint. It includes interactive chat, a cross-project resume picker, print and JSONL modes, native file/search/shell tools, automatic context compaction, and lazy loading of installed Codex and Claude skills. Chats keep their history and captured environment; closing a client leaves its accepted work running in the daemon.

With the development daemon already running:

```sh
strapon                         # New interactive chat in this directory
strapon resume                  # Cross-project session picker
strapon resume SESSION_ID       # Attach to a saved or running chat
strapon continue                # Most recent root chat in this directory
strapon --print 'Inspect the failing tests'
strapon --json 'Inspect the failing tests'
```

Use the built binary's path if it is not on `PATH`. [Development instructions](docs/development.md) cover the build, isolated state directories, endpoint configuration, terminal controls, and piped input.

This is an incomplete replacement for qwen-pi. Managed setup, automatic daemon startup, model loading/unloading, `/settings`, goals, coordinated subagents, MCP/Lightpanda, and migration are still pending. Keep the existing qwen-pi installation available. The workspace targets Apple Silicon macOS and x86_64 Linux; managed backend and real-hardware qualification remain release gates.

The plan retains oMLX and Lightpanda as external engines while moving all harness logic into Rust. The narrowly scoped oMLX compatibility patch remains necessary until upstream fixes the known Qwen4 cache leak.

Author: [sam0x17](https://github.com/sam0x17). MIT licensed. All eight packages have publication disabled; no crates.io release is authorized.

The workspace pins Rust 1.100.0 and supports a minimum of Rust 1.89.
