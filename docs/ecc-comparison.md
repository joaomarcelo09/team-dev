# jg-team-dev and ECC

Assessment of jg-team-dev at `d26cdab` against selected public ECC materials on 2026-12-12. ECC links follow its main branch. This is a source review, with no head-to-head model benchmark.

## Implementation update

This document records the original baseline. The [current implementation](autonomous-delivery.md)
uses automatic project-local guidance and supports post-merge human review with Auto-merge PR on.
The project uses a fixed checklist catalog with no approval step for activating guidance.
The original test baseline appears at the end of this document.

## Architecture snapshot

The [README](../README.md) describes a local team that takes a request through planning, implementation, review and PR delivery.
The desktop and terminal share a Board and serialized Coordinator turns while retaining separate conversations.
The hub owns durable task state, access decisions, queue recovery and provider verification.
The CLI launches role-specific sessions, manages worktrees and passes results back through the hub.
Five embedded skills define what each role should do. Rust code enforces selected transitions independently.
This is a good fit for supervised work across long-running tasks. The goal is autonomous delivery with human review on the merged branch.

## Module map

| Module | Responsibility | Key dependencies |
| --- | --- | --- |
| [Core](../crates/jgt-core/src/lib.rs) | Shared models, policy primitives, sandbox and harness adapters | Configuration, provider evidence, OS and harness capabilities |
| [Hub](../crates/jgt-hub/src/state/board.rs) | Task transitions, worker state, durable coordination | Core, SQLite, [provider verification](../crates/jgt-hub/src/state/merge_verification.rs) |
| [CLI](../crates/jgt-cli/src/main.rs) | Terminal, scheduler, MCP, worker execution and Git operations | Core, hub API, harness binaries, Git |
| [Desktop](../crates/jgt-desktop/src/app.rs) | Conversations, settings, Board and inspection | iced, core, hub and CLI |
| [Skills](../crates/jgt-cli/src/team.rs) | Instructions and handoff formats compiled into the CLI | Hub rules, MCP schemas, CLI behavior |

## Risks and current controls

### High — retry limits and delivery

At the original revision, three completed reviews let a task with unresolved critical findings
advance. The [hub](../crates/jgt-hub/src/state/board.rs) now refuses delivery on a changes-requested
decision regardless of round count. The [Coordinator](../skills/coordinator/SKILL.md) changes
repair strategy before the last attempt and blocks that card after a third rejection.
ECC's [reviewer rubric](https://github.com/affaan-m/ECC/blob/main/agents/code-reviewer.md)
also treats critical findings as merge blockers.

### High — test coverage depends on CI configuration

Independent workers write coverage and rely on CI to run it. The
[pipeline aggregator](../crates/jgt-core/src/pipeline.rs) distinguishes fresh, complete, empty
provider results from missing or stale evidence. The [poller](../crates/jgt-cli/src/tasks.rs)
allows time for checks to appear and blocks on an empty result after the grace period.
A formatting check alone can still satisfy the default policy. Configure required test jobs
for each project using the host verification settings. ECC's
[verification checklist](https://github.com/affaan-m/ECC/blob/main/skills/verification-loop/SKILL.md)
offers a starting point for choosing the checks.

### Medium — assurance varies across harnesses

[Capabilities](../crates/jgt-core/src/harness/mod.rs) already model MCP, permission routing and cost reporting. In some [Codex modes](../crates/jgt-core/src/harness/codex.rs), the Git restriction relies on instructions. The outer sandbox limits filesystem exposure, while permission to perform a particular role's actions is a separate concern. Follow [ECC's support matrix approach](https://github.com/affaan-m/ECC#support-status) and show the effective controls for the selected role, harness and mode before launch. Mark each as enforced, instruction-only or unavailable. Require enforceable Git write restrictions for unattended delivery.

### Medium — behavior across models remains unmeasured

The [two-client validation notes](two-client-validation.md) distinguish fixtures from live harnesses. Add repeatable tasks graded by repository state, persisted events and actual test outcomes. ECC's [eval harness](https://github.com/affaan-m/ECC/blob/main/skills/eval-harness/SKILL.md) distinguishes succeeding once in several attempts from succeeding on every attempt. Use the latter for safety gates. Record model, harness version, skill revision, elapsed time, intervention count and cost when available. Missing cost stays unknown.

## Evolution sequence and acceptance criteria

| Order | Deliverable | Demonstration |
| --- | --- | --- |
| 1 | Review and CI policy in the hub | A third critical rejection stops delivery. Zero checks block the delivery wait. When a suite is configured, unrelated passing checks cannot substitute for it. Required green checks on a new revision require matching review evidence. |
| 2 | Automated regression suite and live smoke tests | Run locked Rust tests in CI. Exercise a queued restart, detached worker reply, third rejection, delayed checks and changed PR head. Run the client journey with real Independent Claude Code and Codex sessions in disposable repos before release. |
| 3 | Capability display and selective expertise | Reuse the five roles. Attach a small Rust or frontend checklist only when relevant. Compare repeated outcomes with and without it on the same tasks and model. Keep it only if quality improves at acceptable cost. |
| 4 | Automatic project memory | From repeated corrections, suggest a project rule with source task IDs. Activate bounded guidance automatically, retire it when evidence falls away, exclude raw transcripts and credentials, and verify workspace isolation. |

[ECC's selective rules](https://github.com/affaan-m/ECC) and [project-scoped learning](https://github.com/affaan-m/ECC/blob/main/skills/continuous-learning-v2/SKILL.md) are useful patterns for the last two steps. Start with one recurring mistake and measure recurrence. Defer a large skill marketplace, additional permanent agents and automatic cross-project learning until the evaluation suite demonstrates a need.

## Validation baseline

I ran `CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo test --workspace --locked --offline --no-fail-fast` outside the restricted sandbox after socket permissions affected the first complete run. Counting each top-level test once, 905 passed, 18 failed and 3 were ignored. The desktop suite passed all 165 tests. The failures were in the hub (15), core (2) and CLI (1). These counts describe the baseline before implementation.

| Investigate first | Observed failure | Why it matters |
| --- | --- | --- |
| [Turn claims](../crates/jgt-hub/src/db/conversations.rs) | Three assertions failed when claiming a subsequent turn across migration, restart or initial completion | A queued user request must become runnable |
| [Worker delivery](../crates/jgt-hub/src/tests/reviewer_launch.rs) | Six failures shared a missing value in the same helper. Two more expected a result or question in the Coordinator inbox | Check message routing and fixture assumptions together |
| [CI repair](../crates/jgt-hub/src/tests.rs) | The hub refused a Git transition expected by the test | Establish whether a repair requires renewed review before changing the guard |
| [Two-client fixture](../crates/jgt-hub/src/tests/two_client_e2e.rs) | The test looked for the CLI under the hub build directory and stopped before the scenario | Verify executable discovery separately from scheduler behavior |

Other failures involved reset, reconnect, sandbox PATH ordering and a missing migration table. Some failures came from obsolete fixtures. No live authenticated agent, desktop interaction or real PR was exercised.

## Local verification after implementation

The same workspace command reported 928 passed, 0 failed and 3 ignored. The concurrent first-run settings test also passed 40 consecutive runs. A temporary hub and CLI smoke test created a task and read the JSON insights report with agent grouping. Live model comparisons, a desktop walkthrough and provider-side merge behavior remain unverified.
