# strapon

A Rust coding-agent harness with a Pi-inspired terminal interface, persistent goal loops, coordinated subagents, and managed local inference.

Implementation is underway following three Claude Fable Max cold reads and follow-up verification of the [plan](docs/implementation-plan.md). See the [review history](docs/reviews/README.md) and [implementation progress](docs/progress.md).

The current development build can execute coding turns through a foreground daemon with an explicitly configured model endpoint. It provides native tools, context compaction, durable cancellation/resume, local IPC, and session inspection commands. The interactive UI, goals, managed setup, and migration remain ahead. Keep using qwen-pi as the installed harness until those gates pass.

The workspace will support macOS and Linux, retain oMLX and Lightpanda as external engines, and replace qwen-pi's agent, interface, installer, configuration, and service-management code with Rust. A narrowly scoped oMLX compatibility patch remains until an upstream release fixes the known Qwen4 cache leak.

Author: [sam0x17](https://github.com/sam0x17). MIT licensed. Crates will be structured for publication, but publishing to crates.io is not authorized yet.

Build and test instructions are in [development.md](docs/development.md). The workspace pins Rust 1.100.0 and supports a minimum of Rust 1.89. All eight packages have publication disabled.
