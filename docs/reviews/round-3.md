# Review round 3

Reviewer: Claude Fable 5.2 (`claude-fable-5-2`), effort `max`, fresh Claude Code session with customizations and memory disabled.

Reviewed commit: `be75cf612afc67a3fb0e36588c4449a986a146bc`.

Reviewed plan SHA-256: `910ab25bfe0029c624511cc6bb7c8be129c445bc621492a94e66435d0743176b`.

The complete numbered plan was supplied twice. No tools or prior reports were available to this reader. The user resolved the documented Linux-profile choice during this review; that answer was recorded separately in commit `d794b43` and was not injected into the cold read. The report below is preserved as returned.

---

# Cold read: strapon implementation plan (L1–252)

**Verdict in brief:** one surviving substantive finding, in §8, needing a few sentences and one gate; everything else is ready.

**Process confirmation.** One reader, with no tools, memory, instruction files, prior reviews, author defenses or delegation.
- **Pass 1:** full linear read of copy 1 with a candidate ledger.
- **Pass 2:** full linear read of copy 2, treating each candidate as my own misunderstanding and updating it as the text bore on it.
- **Disconfirmation audit:** each survivor was checked against the whole artifact (term search, strongest author defense, ownership check). Candidates the text answered are discarded without listing.

Line numbers are those of the supplied copies.

## Overall impression

This is a pre-implementation plan (L3) for a Rust rewrite of the legacy Qwen harness with a daemon, goal loops and coordinated subagents. Each §1 decision is picked up by a contract and a gate. Deferred choices are stated as gates, and inherited measurements are kept apart from strapon evidence (L28). In the four focus areas the contracts are specific enough to write fixtures from, with one exception in §8.

## What works

- **Crash recovery (L114–116):** `prepared -> started -> settled`, `outcome_unknown`, and no automatic replay of unknown mutating operations. The stated limit, "crash recovery, not exactly-once", is a promise the L227 and L229 gates can test.
- **Mail (L172–174):** separate delivered and consumed cursors, a terminal/status event that wakes a waiting parent even without result text, and wait-cycle detection. Lost results, re-injection and mutual waits each have a named mechanism.
- **Goal transitions (L162, L166):** the controller owns transitions, the agent only proposes, and the gates name adversarial cases such as a closing message or weakened root criteria.
- **Shared host (L130–132):** the probe is "access evidence, not inference qualification". The rules cover yielding, re-checking before load, aborting on a lost contract, and deferring without passing the gate or renting hardware.
- **Control layers (L184):** two layers with separately persisted inhibitors, and a refusal that "restores prior admission".

## Substantive finding

**S1. The goal loop's no-progress rule lacks the definition its gate depends on.**

- **Classification:** Premise challenge. A necessary premise is unstated; this is a missing implementation invariant internal to the plan.
- **Target:** five passages in §8 and §11.
  - L162: "repeated failure without progress produces `blocked`", "three unchanged failures trigger blockage", "Repeated unchanged output is not progress".
  - L164: "If work remains, enqueue a continuation".
  - L166: the gates "a closing message alone continues the goal" and "three unchanged failures with no runnable independent work block".
  - L168: "Absence of a work budget does not authorize a tight failure loop".
  - L229: the M3 gate, which adopts exactly the L166 fixtures.
- **Strongest answer in the artifact:** L162 splits the work. The agent supplies semantic judgment through proposals and a remaining-work report, and "the controller enforces the observable conditions", with observables listed. Read generously, a failure is "unchanged" when those observables did not move, restated output does not reset the count, and backoff keeps the loop from being tight. The exact fingerprint is then an M3 detail pinned by the fake-provider gate. Continuing a goal that keeps "closing" also fits the no-budget decision (L14, L18).
- **Ownership and perspective audit:** the agent owns semantic judgment, the controller owns transitions and observable conditions only, and the user owns criteria, pause/cancel and the no-budget decision. The objection concerns only the controller's comparison key. It does not ask the controller to judge semantics or reintroduce an iteration or token budget.
- **Precise remaining failure:** granting that answer, two things are still not derivable.
  1. L162's observables are named as inputs for evaluating a blocked proposal. Nothing says which of them, or which tool-result or workspace deltas, form the key that makes a failure or output "unchanged".
  2. A turn that ends without error, tool effect or accepted proposal has no stated status. L166 says it continues the goal; L162's last sentence implies it is non-progress; backoff is stated only for "retryable failures". For N such turns the text supports both "blocks at three" and "continues indefinitely without backoff".

  The only scheduled evidence is a deterministic fake provider, where verbatim repetition is available. A controller that compares raw output, or counts only errors, passes every §8 gate, while sampled output (L144) need not repeat verbatim. Because L252 discourages escalating routine decisions, M3 would settle this silently. It determines when a detached goal stops drawing on the single inference slot (L44, L124) and surfaces as `blocked`.
- **Proportionate remedy:** local to §8, with nothing else in the goal contract moving.
  - Define progress as a change in named journaled state, for example a different settled tool result, workspace revision, criterion evidence, consumed mail or remaining-work report. Define "unchanged" as its absence between consecutive attempts.
  - State whether no-effect, non-error turns and repeated rejected proposals count toward the three-strike rule and receive backoff. If they do not, scope the "unchanged output" sentence accordingly.
  - Add one fake-provider gate with reworded, no-effect turns (same state, different text) and an asserted outcome.

Audit notes: no other passage defines "progress" or "unchanged" (checked L124, L154, L162–168). External verification is not applicable because the finding is internal.

## Reader friction (exposition, not a blocker)

- **§9 L184, forced stop.** "`--force` first records user-paused runs" reads two ways. Either it marks the cancelled runs as user-paused, so `start` resumes nothing, or it notes which runs were already paused, so `start` resumes the rest. L96 and L166 (a user abort pauses the goal until explicit resume) favor the first, as does the fact that pauses are already durable. The fixture named at the end of that paragraph must encode one reading, so state it outright.
- **§9 L184, engine stop.** "Without accruing model-failure retries" can suggest an ordinary `engine stop` cancels in-flight requests. L128 and the Lifecycle row (L55) say active, queued and loading requests block teardown unless forced. Restating that here removes the doubt.

## Optional preferences

- **§6 L132:** name system RAM beside disk, download, CPU and VRAM. It is implied by "admission" (L126, L130, L134), but on a 64 GiB shared host an enumerated resource contract is easier to watch and abort on.
- **§8 L162:** entries into `blocked` are complete. One sentence on exits, and on whether new mail re-evaluates a blocked goal (L172 wakes only idle or waiting recipients), would finish the state machine.
- **§9 L196 against §1 L17:** trust is elaborated only for "imported" executable resources. A sentence on which project-scoped resources are executable, and whether child worktrees (L176) inherit the root project's trust, would close that decision.

## Net assessment

The remaining work is one local substantive revision in §8 plus a wording fix in §9. No restructuring is needed, and nothing in milestones 0–2 depends on either. The pending Linux quantization/context answer (L134, L252) is an explicitly gated product question, not a plan defect.

**NEEDS_REVISION**
