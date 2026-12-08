# Plan reviews

Each round uses a fresh Claude Fable 5.2 session at maximum effort, with memory and project customizations disabled. The reviewer receives the complete implementation plan and the cold-read procedure, without earlier reports or author defenses. Reports are preserved as returned; their line references apply to the recorded input revision.

| Round | Input | Verdict | Report |
| --- | --- | --- | --- |
| 1 | `15f6988b56376e1a08ed44a7b32651ceef06a8bd` | Needs revision | [Full report](round-1.md) |
| 2 | `26e0ff3a51d90c8261dce1e7f5cadf8415e1985d` | Ready; optional clarifications | [Full report](round-2.md) |
| 3 | `be75cf612afc67a3fb0e36588c4449a986a146bc` | Needs a local progress-rule repair | [Full report](round-3.md) |
| Follow-up verification | `6f74e0a6222a6443d38a5bc8241c6b733e282838` | Ready; remaining finding resolved | [Full report](verification.md) |

Round 1 changes:

- Defined a persistent per-session environment snapshot for daemon-owned tools, child inheritance, refresh, restart, and exclusion from exports/logs/model context. Added service-managed environment tests.
- Added explicit completion, failed/missing verification, blockage, independent-work, and pause/restart gates. Named the goal controller as the owner of state-transition validation.
- Made Linux qualification-host access a prerequisite, with no assumed access or unapproved rental.
- Defined print/RPC detach behavior and the limited lifetime and recovery behavior of ephemeral sessions.
- Named structured Git worktree/integration tools and the Git prerequisite.
- Keyed daemon locking and socket placement to the canonical state directory.
- Made child sessions directly selectable from the resume picker.
- Added measurements for prefix-cache retention and prefill cost when alternating agents.

Round 2 found no substantive blocker. The next revision addresses its non-blocking notes:

- Specified goal-criteria ownership and edit/replace/queue/reopen commands.
- Defined turn abort as pausing an active goal, with an explicit-resume test.
- Named mailbox wake conditions and child termination notifications.
- Separated whole-runtime controls from engine-only controls and defined deliberate shutdown behavior.
- Isolated the extension SDK behind a minimal Cargo feature and added snapshot cleanup rules.

New user input after the second review supplied a shared Linux qualification host. The plan records its hardware, requires yielding to existing training jobs, and keeps connection details outside Git. During round 3, the user chose the already-described option of a smaller Linux quantization/context profile while preserving both Qwen variants and the Mac profile. The final document records that choice; round 3's frozen input still listed the choice as pending.

The review approves an implementation plan only. Linux backend feasibility, runtime behavior, performance, and migration still require the planned implementation gates.

Round 3 found one substantive gap: the no-progress rule did not define its comparison state or cover differently worded, successful no-op turns. The revision defines a journaled per-work-item fingerprint, excludes volatile bookkeeping and rephrasing, specifies persisted backoff/exhaustion, and adds adversarial fixtures. It also clarifies forced-stop effects, ordinary engine-stop protections, blocked-goal recovery, project-resource trust, and system-RAM admission on the shared host.

Targeted follow-up verification read the complete revised plan and checked these local repairs against the third report. It confirmed that the remaining substantive finding and wording issues were resolved, found no blocking contradiction, and returned READY. This was verification, not a fourth cold read. The report retains two non-blocking notes for milestone-3 fixtures; it explicitly says neither needs another plan change or review round.

Review completed December 8, 2026. After verification, only the plan's status and review index were updated; its technical body is the verified revision.
