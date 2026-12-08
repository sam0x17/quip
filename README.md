# strapon

A Rust coding-agent harness with a Pi-inspired terminal interface, persistent goal loops, coordinated subagents, and managed local inference.

The project is in design. Start with the [implementation plan](docs/implementation-plan.md). There is no installable strapon binary yet.

The workspace will support macOS and Linux, retain oMLX and Lightpanda as external engines, and replace qwen-pi's agent, interface, installer, configuration, and service-management code with Rust. A narrowly scoped oMLX compatibility patch remains until an upstream release fixes the known Qwen4 cache leak.

Author: [sam0x17](https://github.com/sam0x17). MIT licensed. Crates will be structured for publication, but publishing to crates.io is not authorized yet.
