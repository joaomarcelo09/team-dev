# Autonomous delivery and project guidance

Enable **Auto-merge PR** in Settings for projects where you review changes on the merged branch. The app preserves the existing setting on upgrade. Only the Git-coder performs delivery. The hub verifies the matching merged PR before marking the task Done.

## What happens when a check fails

| Event | Automatic behavior |
| --- | --- |
| Review requests changes | The Coordinator records the boundary and starts a fresh coder. The next review covers the repair. |
| Second rejection | The Coordinator changes the repair approach for the final attempt, including a targeted regression case. |
| Third rejection | The hub refuses automated delivery. The Coordinator blocks the card with the outstanding findings and continues unrelated work. |
| Failed CI | The Coordinator uses the verified failure report for a separate repair round. The Git-coder pushes a distinct commit and observes the new head. |
| Checks still registering | The CLI waits for the same head. A changed head restarts the registration grace period. |
| No checks registered | An immediate observation reports `no_checks`. A completed wait reports `blocked`. The PR stays open. |
| Provider unavailable, evidence stale or incomplete | Delivery cannot proceed on that evidence. |

The app enforces Board transitions and reports provider evidence. The Git-coder follows the merge instructions in its skill. Configure repository branch protection to enforce the same rules on direct provider operations outside the app.

## Named checks

The default accepts a nonempty set of passing provider checks. To require test coverage specifically, use the canonical workspace path and exact provider job names in the **host** configuration at `~/.config/jg-team-dev/config.toml`. Keep the existing Git settings.

```toml
[verification."/home/me/my-app"]
required = ["build", "unit tests"]
fallback = ["integration suite"]
```

Here, both primary jobs or the alternate suite must be present. All observed checks must pass, even when the alternate suite is present. Omit `fallback` to require only the primary suite. A missing required name with unrelated green checks stays pending until the wait times out. The hub reads the host policy before and after observation. These settings select existing CI jobs. They do not start jobs or run a shell command from the repository.

## How learning works

Fresh coder and reviewer briefs receive short checklists for Rust, frontend and database work based on words and file extensions in the assignment. Several can apply at once. A resumed worker retains its own context. Git-coder, planning and Coordinator instructions stay independent.

The hub extracts distinct finding categories from the current review cycle in SQLite. For each workspace, the most recent eight visible Done cards with a recorded approval form a rolling sample. Three distinct cards with the same category activate a predefined checklist item. Multiple findings or rounds on one card count once. The item drops out when its support falls below three. No confirmation, background model, new database or global memory is involved. A missing history response leaves the task-specific checklist available.

Only predefined text is injected. Raw findings, comments, chat messages and credentials never become learned instructions. The system learns which topics recur. It cannot infer a new architecture rule from free-form feedback or change delivery policy. An active topic indicates recurrence, not measured improvement.

## Reading the results

From the workspace folder, run

```sh
jg-team-dev task insights
jg-team-dev task insights --by-agent
```

The terminal and desktop Boards show the same summary for non-archived cards. The JSON report includes candidate and active topics, supporting task keys and the sample size. Archiving a task removes it from the sample. Reopening a card starts a new review cycle.

- `first_pass` counts reviewed Done cards approved in one recorded review. Divide by `reviewed` when nonzero. `reviews` and `ci_repairs` include in-progress cards.
- `mean_delivery_seconds` uses creation through completion for Done cards with valid timestamps, including queue time.
- `execution.runs` counts worker completion events on visible cards, including earlier attempts. `successes` counts events reporting `ok=true`. A process can succeed and still request changes.
- `execution.usd` sums only reported amounts. Check `reported` against `runs` before comparing costs. Zero reports means unknown cost.
- `--by-agent` reads task activity logs to group runs by role, harness and model. `seconds` covers only `timed_runs`. Changes in task mix can affect comparisons.

For a controlled comparison, use disposable workspaces with the same starting revision, tasks, harness and model. Repeat each task, grade the resulting repository with the same tests, and record first-pass approval, CI repairs and elapsed time. Reject any change that permits unresolved findings or stale provider evidence to authorize delivery.
