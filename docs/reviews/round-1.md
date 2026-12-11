# Review round 1

Reviewer: Claude Fable 5.2 (`claude-fable-5-2`), effort `max`, fresh Claude Code session with customizations and memory disabled.

Reviewed commit: `15f6988b56376e1a08ed44a7b32651ceef06a8bd`.

Reviewed plan SHA-256: `9e0f37e9ef34cdc39934d096eb22b9bbbf86b33b577588d809a69b8817651f56`.

The report below is the reviewer's output. Its line references refer to that revision.

---

Audit complete; the report follows.

# Cold-read review: `docs/implementation-plan.md`

**Verdict: NEEDS_REVISION.** Two local additions are needed; nothing in the architecture, scope, or milestone order has to change.

**Process confirmation.** I read the complete plan twice, in order (239 lines each time, no truncated output). The second read carried a ledger of every negative impression from the first and tried to defeat each one against the plan's own text. I then reopened the passages behind every surviving item. Read was the only tool used; I opened no other file (no `AGENTS.md`, `CLAUDE.md`, memory, or `docs/reviews/`) and edited nothing. I did not verify the external pins (commits, versions, model revisions), and no finding depends on them.

Line numbers refer to `/Users/sam/workspace/strapon/docs/implementation-plan.md`.

## Overall impression

This is a standalone implementation plan for a Rust rewrite of the legacy Qwen harness, adding a daemon, durable goals, and coordinated subagents. Scope is fenced, feasibility risks are gated early with explicit failure branches, and recovery and concurrency are written as testable invariants. Two things are missing, each a few sentences long. The remaining items are one-line clarifications.

## What stands out as working

- **Stated limits on recovery (§5, lines 108–110).** The `prepared -> started -> settled` journal comes with "This provides crash recovery, not exactly-once shell/network effects", and an unknown mutating outcome blocks instead of replaying.
- **Four separate controls (§6, line 116).** Splitting agents, resident engines, backend concurrency, and admission, plus "A queued or blocked agent must not hold an inference permit", turns the one-engine parent/child case into a named deadlock test (line 215).
- **Capacity is measured, not read from metadata (lines 120, 228).** Context capacity is the minimum of model, backend, and tested hardware, and full context is "never inferred from a unit test".
- **The Linux gate has a failure branch (line 126).** If neither backend qualifies, the plan records a release blocker and returns to the user; remote-only Linux is ruled out as a silent downgrade.
- **Migration avoids guessing (lines 202–206).** Unknown context-affecting entries make a session read-only, import is idempotent by identity and digest, and rollback "does not ... pretend they have been converted back into the reference agent's format".

## Substantive observations

### 1. The environment of daemon-owned tool processes is never defined

**Classification:** Premise challenge: a necessary premise is absent (in plan terms, a missing invariant). Moderate severity, small repair.

**Target:** `/Users/sam/workspace/strapon/docs/implementation-plan.md:180`, "Shell tools launch the user's configured shell with explicit cwd, process groups, timeout, and bounded captured output". Read it with §5 lines 96–100 (the daemon owns execution, is supervised by launchd or systemd, and resumes work when the service starts) and the parity rows for `bash` (line 58) and `!`/`!!` (line 64).

**Strongest answer in the artifact:** The plan clearly considered process context. Cwd is explicit (line 180) and tracked per session (line 62). Lightpanda has "inherited paid search credentials removed" (line 184), which implies children inherit from the daemon unless stated otherwise. "The user's configured shell" can build an environment from its startup files. Line 238 leaves routine implementation decisions to implementers, and the milestone-2 real Mac coding task (line 214) would expose a missing `PATH`.

**Ownership and perspective audit:** Three processes could own the environment a tool sees: the client terminal that created the session, the daemon as its service manager started it, or a shell spawned at dispatch. The plan assigns cwd to the session and process ownership to the daemon (lines 96, 108). It assigns the environment to none of them. The objection uses only actors the plan already has.

**Precise remaining failure:** Granting all of that, the default that falls out is the login service's environment, not that of the terminal where the run started, and after boot recovery (line 100) no such terminal exists. §1 lists daemon ownership as a new decision (line 14), so in the baseline a run lives in its terminal; "Preserve current workflows" (line 13) therefore needs a rule here. The candidate rules differ in the places line 220 wants reviewed before parallel work (session schema, execution recovery):

- **Capture from the client and persist:** changes the session-creation frame and session record, and stores variables the plan itself recognises can carry credentials (line 184), which touches "no secret expansion in exports" (line 66).
- **Capture without persisting:** a resumed run's tools see a different environment than before the restart.
- **Resolve from shell startup files:** reproducible, but drops whatever the launching terminal had set, and doesn't obviously cover MCP stdio servers and extensions, which are also daemon children (lines 92, 112).

No evidence item pins any of this. The built-in tools row covers paths, edits, timeouts, and exit codes. The milestone-2 task can pass with a foreground daemon started from a development shell (line 98 supports that mode), so the difference can stay hidden until the service install in milestone 5.

**Proportionate remedy:** Add two or three sentences in §5 or §9 covering three points:
- which environment tool processes receive (shell tools, `!`/`!!`, MCP stdio servers, extensions, child agents);
- whether it survives a daemon restart;
- how credential-bearing variables stay out of exports.

Add one evidence clause: run the shell-tool fixture under the service-managed daemon and again after a restart, asserting the specified environment.

### 2. No gate exercises the goal-completion rule

**Classification:** Internal inference failure: the listed gates do not entail one of the §1 decisions. Low-to-moderate severity; one gate clause.

**Target:** `/Users/sam/workspace/strapon/docs/implementation-plan.md:19`, "The agent verifies stated acceptance criteria and runs applicable tests before marking a goal complete", and its body form at line 154. Set these against line 24 ("The complete release requires all gates below") and the gates at lines 215, 226, and 228.

**Strongest answer in the artifact:** §8 states the rule normatively. Completion records evidence per criterion plus verification results, and "An assistant's polite closing sentence alone is not completion" (line 154). `blocked` has enumerated causes and a three-unchanged-failures rule (line 152). Milestone 3 delivers the "Goal state machine" (line 215), fast CI includes tests (line 224), and a gate column need not list every unit test. §1 names who verifies, so the mechanism is a routine decision under line 238.

**Ownership and perspective audit:** Criteria belong to the user ("stated"; "The user can change criteria"). Verification and the completion claim belong to the agent (line 19). The check belongs to the goal controller (line 154). The blocked claim belongs to the model (line 152), but the condition that overrides it, "if useful independent work remains", has no named owner. The objection concerns the gate set, not how a model will behave.

**Precise remaining failure:** Other §1 decisions have named evidence: trust fixtures (line 65), the native extension example (line 216), parent/child restart and mail (line 215), worktree integration with conflicts (line 228), and existing-install and rollback rehearsals (line 217). The milestone-3 gate tests detachment, restart, mail, duplicate mutation, and deadlock; the fault list and live list add nothing on completion. A goal loop that marks completion on the model's closing message can therefore pass every gate the plan names, which is the outcome line 154 forbids. Since line 24 makes those gates the release criterion, passing them does not establish this decision.

**Proportionate remedy:** Add a fake-provider fixture set to the milestone-3 gate:
- a closing message without a completion record continues the goal;
- a completion record with a missing or failing verification result does not complete it;
- three unchanged failures block it;
- a paused goal stays paused across a daemon restart.

Also name who decides "useful independent work remains", so that fixture can be written too.

## Reader friction and calibration questions

None of these needs a revision round by itself; each is about a sentence.

- **Linux qualification host (dependency order).** Milestone 0's gate needs a real CUDA inference fixture (lines 124, 212), and later gates need real Linux hardware (lines 217, 228). The plan names the Mac (lines 34, 218) but no Linux host or how one is obtained, and the escalation rule (line 238) covers only gates that show infeasibility. Naming the host, or listing access to one as a milestone-0 input, makes the first gate runnable as written.
- **Ephemeral and non-interactive clients (ambiguity).** "Closing a client detaches it" (line 96) is clear for the TUI. For print mode, RPC, and ephemeral sessions (line 66) it leaves three things open: whether the run outlives its client, whether an ephemeral session appears in `strapon resume`, and whether it is "eligible" for restart recovery (line 14).
- **"The Git tool" (ambiguous referent).** Line 166 has the parent integrate "through the Git tool", but none appears among the seven built-ins (line 58) or the agent tools (line 160).
  - If it means Git through `bash`, say so.
  - If it is a native tool, it belongs in the tool list and the milestone-3 deliverable, since "subagent integration" is fault-tested (line 226).
  - Either way the harness creates worktrees itself, so Git belongs in the dependency choices (line 88) or the setup prerequisites (line 194).
- **Daemon lock key (concurrency).** The lock is per config home (line 98), but the database it protects lives in the state directory, which has its own override (line 102). Two config homes sharing one state home would each hold a lock. The socket ownership check may catch this, but the plan doesn't say where the socket lives. Keying the lock on the state directory closes it; this matters mostly for test instances running beside a real one.
- **Child agents in the picker (agreed-feature wording).** §1 says the picker includes detached runs "and their child agents" (line 15). §9 gives each chat a "child count" (line 170), with transcripts reached through the parent's activity view (line 162). If the count is the intended reading, nothing changes; if children should be listed or attachable from the picker, §9 should say so.
- **Optional: scheduling and prompt cache.** The baseline's own figure, about six minutes for an uncached million-token request (line 41), means the cost of alternating agents on one engine depends on how many conversation prefixes the backend keeps warm. Fair scheduling (line 118) is specified without that term. Consider adding it to the per-backend capability probes. This is a measurement suggestion, not a claim about how oMLX behaves.

## Net assessment

The remaining work is substantive but local: one missing invariant and one missing gate clause, both fixable in a single short edit. The friction items are optional clarifications.

**Final verdict: NEEDS_REVISION**
