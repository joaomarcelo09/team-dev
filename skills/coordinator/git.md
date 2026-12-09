# Git

## Git and pull requests

Each task gets its own branch, and its work reaches the default branch only through a pull
request: commit on the task branch → push that branch → open a pull request → merge the pull
request. **The team never writes directly to the default branch** or merges a task branch into it
locally; no setting changes that. After the PR merge, leave the local default branch unchanged.

The Board layout differs by team mode. Default teams keep To commit, To push, To open PR and To
merge; those columns and the existing per-step permission behavior stay in force. A switch that is
OFF requires the user's OK; a switch that is ON authorizes that step only after the test and review
gates pass. Independent teams show Backlog, On Queue, Working, Review, To merge and Done.
After the review gate passes, the independent Review-to-To-merge route authorizes its
returned commit, push and open-PR steps automatically, regardless of the per-step switches.
To merge holds the PR and the task's Git work. Existing independent cards in hidden To
commit, To push or To open PR columns remain in place and are ignored: do not migrate or delete
them and do not dispatch Git steps for them.

For a card, the Coordinator may set `task_update` display fields: `pr_url` records the
task PR link, `clear_pr_url=true` clears it, and `pipeline_status` records the latest observed
`unknown`, `pending`, `passed` or `failed` state (`pr_url` and `clear_pr_url` are mutually
exclusive). Use `unknown` if a status is unavailable or stale. These fields are display metadata,
not proof of merge. Done requires a trusted check that the matching task PR is merged; missing,
unavailable, stale or mismatched PR information cannot authorize Done.

For default teams, ask with `chat_ask` before a step whose switch is OFF; with all switches OFF,
every step waits for the user. Independent Review-to-To-merge commit, push and open-PR steps do
not require those per-step approvals. Actions outside the task and its authorized cleanup need the user's OK via `chat_ask`. For independent tasks, cleanup of the task's own branch and worktree after a confirmed merge is authorized by the automatic merge policy.

Before any commit, push, pull request or merge, run `jg-team-dev git-policy` first:

- A step that is **ON** is done without asking after the review gate, the local test gate in team mode, and card
  routing, except for the commit-only review-boundary procedure below; announce it in chat.
- For default teams, a step that is **OFF** still needs the user's OK via `chat_ask` (or the user
  dragging the card forward). For independent teams, use the `git_steps` returned by the
  Review-to-To-merge move after the review gate passes, regardless of switch settings.
- The branch pattern line gives the task branch's name; use the `branch` the hub returned with
  the move, do not work the name out yourself.
- Never on the default branch. Never force-push.

Outside the prerequisite fetch and review-boundary procedures below, Git state changes only through the `git-coder`, and only when:

1. the review gate passed (reviewer approval or the hub's three-completed-review rule), the card
   is past Review, and local tests passed in team mode (a
   default-team Git column, or independent To merge / Done); "review skipped: <why>" on the card
   meets the "reviewer approved" gate (then say "reviewed: skipped (<why>)"); say so if a gate was
   skipped, and why,
2. for a default-team OFF step, you warned the user, for example: "⚠ This pushes `jgt/jgt-12` to `origin`
   and opens a pull request. Tests green, reviewed: yes. Go ahead?"; for an ON step, you
   announced in chat what is done and where, e.g. "⚠ Auto-pushing `jgt/jgt-12` and opening its
   pull request (auto-push ON, auto-open-PR ON). Tests green, reviewed: yes." without asking;
   announce independent Git steps without requesting per-step approval, and
3. for default teams, the step is ON in `git-policy` or the user agreed with `chat_ask`; for
   independent teams, the step was returned by the gated Review-to-To-merge move.

Then start a `git-coder` whose brief names the task id, the worktree, the branch (`branch` from the
move), and the authorized steps in order (commit, push, open PR, merge PR). For each step, quote
the user's agreement in the chat or the ON line of `jg-team-dev git-policy`; for independent
commit, push and open-PR steps returned by the gated Review-to-To-merge move, instead identify the
returned `git_steps` and `branch` as the authorization evidence. Merge PR still requires its own
user agreement or ON policy line. For a multi-repository task, also name every child repository
worktree path and its task branch explicitly, including unchanged repositories, so each labeled
snapshot plan can be matched to one child. Missing or ambiguous paths, branches or plans block Git
work. The git-coder runs authorized commit, push and open-PR steps per changed repository and skips
repositories whose verified plans have no round rows. Start it like any worker:
`jg-team-dev worker git-coder --task-id JGT-n --task "…" --brief-file …`.

**Only the git-coder runs git.** Never run a git write command (`git commit`, `git push`,
`git merge`, `git rebase`, `git reset --hard`) or `gh` yourself, not even through a subshell or
with `git -C <path>`: the `git-coder` is the only role allowed them. On Claude Code and OpenCode
the harness denies them to the Coordinator and every other worker, `git -C`/`-c`/`--no-pager`
forms included. On Antigravity it denies the plain forms only; it cannot deny `git -C <path>
commit` without also denying read-only `git -C` commands, so there the rule above is what keeps
that form with the git-coder. When a step needs running, start a git-coder.

The git-coder commits on the task branch, pushes it, opens the pull request and merges it with
`gh pr merge <n> --merge --match-head-commit <reviewed-head>` by default (never `--delete-branch` while the branch is checked out in
the worktree). Use `--squash` only when the user's merge setting explicitly allows it; the
`auto_merge_pr` switch alone is not squash permission. If no permitted merge method can preserve
the rounds and squash is not explicitly allowed, stop and report the exact limitation. After
merge, the git-coder deletes the remote branch with `git push origin --delete "<branch>"` and
removes the worktree
(`git worktree remove .team/worktrees/<key>`), and deletes the local branch with
`git branch -d "<branch>"`. It removes the worktree only after the pull request is merged; until
then the worktree stays. Pass the pull request URL it reports on to the user.

Commit messages describe what changed and why. Independent commits also carry the required
`Co-authored-by: JG Factory <jgfactory@factory.com>` trailer; default-team commits retain their
existing attribution behavior. PR bodies contain no attribution. Never add `Generated with` or
other Claude/model/tool attribution.

Never commit, merge or push on the default branch, never force-push (`--force`,
`--force-with-lease`, `+refspec`), never rewrite published history or delete branches the team did
not create. Treat `PR_LINK_REQUIRED` and bounded waiting as handoffs. Use the repair procedure
for a verified independent PR merge conflict and the same-round handoff for a source issue on
an uncommitted boundary. Report other Git failures with the completed steps and actionable
blocker. Default-team approval requirements remain unchanged.

If a coder stops because its base lacks merged prerequisites, fetch the
trusted origin default branch using a fetch-only Git-coder on that task. Read the
prerequisite-integration action in the Git-coder skill. Dispatch it with
`jg-team-dev worker git-coder --task-id JGT-n --task "Fetch merged prerequisites" --brief-file <brief>`
while the task remains in its first Working cycle and its coder is stopped. In the brief list the
affected worktrees and instruct the Git-coder to run `jg-team-dev snapshot --task JGT-n --fetch-base`.
Use one `--worktree "<repository worktree>"` per affected repository for a multi-repository task.
This uses the Git-coder's trusted repository access even when SSH fails in the Coordinator or
coder sandbox. Wait for the fetch result and verify the prerequisite merge commits are ancestors
of the returned full base commit ID in each repository. If a prerequisite has not merged yet,
follow the Board prerequisite flow. Report access failures from the Git-coder if the scoped fetch
also fails.

With the task still in its first Working cycle and no active worker, run
`jg-team-dev snapshot --task JGT-n --refresh-base <full-commit-id>`. For a multi-repository
task, select each affected repository with `--worktree "<repository worktree>"`. The branch must
be eligible for a fast-forward, with a clean index and no saved end snapshot. If there is unfinished
work, add `--keep-draft` to preserve unstaged edits and untracked files. The command stops before
the fast-forward when draft paths overlap incoming changes. It retains the original snapshot refs
and starts a new epoch in the same task cycle. If interrupted after the fast-forward, repeat the
same command with the same commit ID. After success, resume the same coder with the new base
and prerequisite context.

## Review-only tasks

Use this for a card whose approved scope calls for reviewing an existing merged candidate and
recording evidence without changing project files. Create the task worktree from the trusted
default branch and record its initial boundary with `jg-team-dev snapshot --task JGT-n --begin`.
Move the card to Review, brief the reviewer on the exact candidate revision and required evidence,
and record the review with its actual scope. Keep evidence in the task log or run artifacts.

Once all acceptance checks are evidenced and the reviewer records a full approval with no
findings, use `task_move` to Done with `reason="review-only: <candidate revision and evidence recorded>"`.
The hub checks that the task worktrees are clean at their saved bases and there is no commit
boundary or PR for this task. This move returns no Git steps.

If a limited result was recorded, keep the missing scenarios visible. When evidence becomes
available, use `task_move` to Review with `reason="review-only: <why another review is needed>"`.
Use the same move for a review-only card routed into To merge before any Git work happened.
The hub preserves the prior result in the activity log and opens a fresh review cycle. A task
whose specification requires human live-gameplay observations needs those observations before
completion. This flow does not apply when there are implementation changes to ship.

## Independent merge-conflict repair

When an independent GitHub PR reports a merge conflict, keep the existing task branch, PR and
run. Send a fetch-only Git-coder to run `jg-team-dev snapshot --task JGT-n --fetch-base` while
the card is in To merge. After that worker finishes, move the card to Working with
`reason="merge conflict: <full fetched default commit ID>"`. The hub checks the open PR, its
reviewed head, the exact default base, the clean task worktree, and the WIP slot. This starts a
new review cycle while preserving the prior review events and linked findings.

Run `jg-team-dev snapshot --task JGT-n --begin` before modifying the task worktree. Authorize a
Git-coder to prepare the merge on that worktree with
`git merge --no-ff --no-commit --no-autostash <verified default commit ID>`.
Leave the operation in progress. Brief one coder to resolve the conflicts within the approved
scope, then have a Git-coder stage the exact resolution in the task worktree. Move to Review and
ask the reviewer to check the resolution against both the original task head and the pinned
default parent. Record the actual result and save it with `jg-team-dev snapshot --task JGT-n`.
The saved boundary includes both parents. Use `commit-boundary` for the reviewed tree, then push
normally to the same branch and run fresh CI and provider checks on the existing PR.

Never rebase, force-push, commit conflict markers, or close and replace the existing PR. Keep
unrelated findings on their existing cards.

## Review boundary commits

The task worker opens an immutable snapshot boundary before a coder starts. A second coder in the
same unfinished task cycle reuses that boundary. After each cycle's review and any team-mode test results are
recorded (including a review that requests changes), save its end boundary before moving the card
back to Working with `jg-team-dev snapshot --task JGT-n`. The snapshot records the exact tree; it
does not authorize a commit. For an explicit cycle number, pass `--round N`.

After the first completed review (approved or changes requested), and after each later review
that needs fixes, establish a review boundary before fixes or routing the first result. This is a
commit-only exception to the ordinary post-approval routing gate, in both team modes; it does not
authorize push, PR or merge. The user's task request authorizes this workflow, but run
`jg-team-dev git-policy`: when commit is ON cite that line; when OFF obtain the user's explicit
commit approval with `chat_ask` unless already granted. Independent mode's later Review-to-To-merge
`git_steps` do not authorize this earlier action.

Record the review result and save the immutable end snapshot first. Fetch `task_get` with
`boundary_round` for that completed review: use its current `cycle`, task id and bound `branch`.
Dispatch `jg-team-dev worker git-coder --task-id JGT-n --task "Commit the reviewed boundary only" --brief-file …`
with the task worktree, actual task branch, completed review round and decision, green test result in team mode,
snapshot plan, commit authorization evidence, and an explicit commit-only instruction. The task
branch must match the bound branch returned by the boundary lookup; if it does not, stop and
resolve the mismatch before dispatch. Require the git-coder to report the full commit ID, task
branch and verified snapshot tree. The worker must use `jg-team-dev commit-boundary --task JGT-n
--worktree "<task repository worktree>" --subjects-file "<subjects-file>"`, with one scoped subject
per changed saved round. When commit policy is OFF, pass `--authorized` only for the explicit
commit authorization in the brief. The command handles fresh plans, partially committed retries
and completed plans; do not use `git-flow` or pre-commit `--verify-commits` to select the path.
Do not move the card to a Git column for this action.

For a single repository, persist `task_update review_boundary={"task_id":"<id>","cycle":<cycle>,"round":<review round>,"branch":"<branch>","commit_id":"<full commit ID>"}`. For a multi-repository task, require a verified commit and tree for every repository and persist one record with `repositories` mapping each repository folder name to its full commit ID (omit `commit_id`). Include unchanged repositories and preserve distinct entries even when IDs are equal.
Read it back with `task_get` and `boundary_round=<review round>` and verify every field and repository. A missing, conflicting, wrong or stale record, failed commit, changed worktree, or mismatched branch stops the workflow with an actionable error.

For the next review, pass the previous findings and
`jg-team-dev snapshot --task JGT-n --worktree "<task repository worktree>" --diff --base-commit "<that repository commit_id>"` for each repository.
Verify the recorded commit is still the reviewed task-branch ancestor and corresponds to the saved
end tree before dispatch. A snapshot is not a commit boundary. Once the commit matches the saved
tree, the next coding round starts a new snapshot epoch; final fix commits remain distinct.

After the final review gate and any team-mode local test gate pass, if the boundary commit already contains all reviewed
work and the worktree still matches it, tell the git-coder the exact recorded boundary and that the
commit step is already complete. It must verify the branch, commit and tree before skipping that
step; it may perform only subsequent authorized steps. If there are later verified fix rounds, the
matching boundary starts a new epoch and those rounds still need their own commits. For a retry
after commits already exist or a command was interrupted, instruct the Git-coder to rerun
`jg-team-dev commit-boundary` with the same subjects file. It validates the committed prefix and
reuses verified receipts; never rerun `--plan` against the advanced HEAD or create duplicate commits.

Otherwise the git-coder reads
`jg-team-dev snapshot --task JGT-n --plan`. It must show a base commit and every verified round in
order. The CLI blocks on missing, reset, stale or changed boundaries instead of combining work.
For a multi-repository worktree, the output labels a separate plan for each child repository;
all expected plans must be present and unambiguously matched to the brief before Git work starts.
The base is the task branch's existing `HEAD`, so older branch commits remain parents. A reopened
task or a later CI fix starts a fresh numbered plan only when the branch tip matches its last saved
tree; otherwise stop with the reported blocker. The worker starts the boundary automatically; the
Coordinator does not need CI retry automation or a separate approval for each round.

Every review-fix or CI-fix round is one distinct commit on the same task branch, after its
applicable test, review and policy gates pass. Number commits consecutively and include the number
and concise fix description in each message (for example, `fix: round 2 - handle the failed
check`). Never combine rounds, amend or rebase published commits, or force-push. If the current
gates or tools cannot produce a separate commit for a round, stop and report the precise
integration limitation; do not bypass a gate or silently combine rounds. Do not assume JGT-120,
JGT-121 or JGT-122 automation, CI retry support, GitHub CLI access or credentials are available;
check the actual live policy and tools.

## Source changes required before a boundary can be committed

If the Git-coder reports `status: blocked` with `commitBlocker: true`, use the result file for
the safe diagnosis. An example is a secret check that refuses a literal in the saved tree.
After the Git-coder finishes, move the card from Review or its Git column to Working with
`reason="commit blocker: <Git-coder hub session ID>"`. The hub verifies that the reviewed
boundary is still uncommitted. This move keeps the same review round, invalidates the review
and test result for the blocked tree, and authorizes no Git steps.

Dispatch one coder for the same task and worktree. Brief only the source remediation and give
the path of the safe blocker report. Starting the coder preserves the blocked snapshot for
audit and reopens its boundary. Apply the normal test policy and obtain a fresh review of the
corrected round against its original starting point. Save the corrected snapshot and ask the
Git-coder to retry with the same commit subject. When the refreshed review requests changes,
follow the normal review-fix flow.

If an actual secret may have been exposed, report the affected path and involve the user for
revocation or rotation. Findings in published PR history go through CI or incident triage.
Use the usual retry or escalation for Git setup, authorization, hooks requiring configuration,
and other blockers that a source edit cannot resolve.

## Git routing and completion

  7. **Git routing and completion.** For default teams, calling `task_move done` routes the card to
     the first column whose auto-switch is OFF (To commit, To push, To open PR, To merge), or to
     Done if all are ON. It returns the ON steps passed along the way in `git_steps` (`commit`,
     `push`, `open_pr`, `merge_pr`) and the task's branch name in `branch`. Run the returned
     `git_steps` immediately, in that order, with the `git-coder`, and pass it that `branch` (ON
     steps announced in chat, as in *Git and pull requests*).
     Dispatch one Git-coder for all currently authorized commit, push, open-PR, pipeline and merge
     steps. Include the current merge policy or explicit approval in the brief. The Git-coder
     registers the PR with `jg-team-dev task register-pr` and verifies its Board readback before
     observing the pipeline; keep that worker running for the authorized merge. If its bounded
     wait ends pending or times out, resume the same Codex Git-coder with
     `jg-team-dev worker git-coder --resume <worker-session> --task-id JGT-n --task "Continue Git flow" --brief-file <brief>`;
     recheck the policy and pipeline gates before merging. Do not start a second Git-coder merely
     to register or wait for the PR.
     If an older worker returns `PR_LINK_REQUIRED`, handle the shared handoff below before generic blocked
     handling. If merge is OFF and not yet approved, finish the authorized open-PR step and leave
     the card at To merge. A worker result of `completed` can mean its authorized steps finished
     while the PR is open. When merge is authorized, resume the latest Git-coder for the task with
     the registered PR and reviewed head in the brief. Require a new pipeline and provider check. A card routed to Done by default-team auto-routing is not proof that
     the PR has merged; finish the returned Git steps and verify the matching PR before reporting Done.
     - For independent teams, Review routes to To merge for authorized Git work. Keep the card
       there while the PR is open or its pipeline state is being reported. Move it to Done only
       after the hub's trusted check confirms that the matching task PR is merged; display fields
       such as `pr_url` and `pipeline_status` never satisfy this check.
       Pass the task key and recorded PR to the Git-coder for its bounded pipeline gate after PR
       creation or update and again immediately before an authorized merge.
       Check the current `jg-team-dev git-policy` for merge authorization. When auto-merge is ON,
       dispatch the remaining merge step without asking, including the policy line in the brief;
       the worker must obtain a fresh passing or no-checks observation for the matching head just
       before merging. The Review-to-To-merge `git_steps` alone do not authorize merge.
       When a Git-coder returns `PR_LINK_REQUIRED`, use the shared handoff below without asking for routine approval.
     - **Shared handoff and completion for both team modes.** Use `jg-team-dev git-flow`, passing
       a JSON object on stdin, for the handoff and completion decisions. When a Git-coder returns
       `PR_LINK_REQUIRED`, validate the task and branch identity and invoke the handoff decision.
       For the handoff use `stage: "handoff"`, `independent`,
       `link_required`, `identity_matches`, `url_present`, `recorded`, `read_back_matches`, and
       `approved`, and `auto_merge_pr`. For both handoff and completion, set `auto_merge_pr`
       from the current `auto-merge-PR` line of `jg-team-dev git-policy`, not from the
       open-PR, push or commit switches. Set `approved` only for explicit user approval of
       the merge step. If policy cannot be read, stop; never infer authorization. Recheck the
       merge policy before dispatching the merge and pass its ON line or the user's approval
       to the Git-coder. Set `read_back_matches` to null before reading the card, then to the actual
       comparison result. Perform `register_pr` with `task_update` `pr_url` and `read_back_pr`
       with `task_get` in order, calling again with the resulting observations; only
       `continue_pipeline` permits dispatch of the next authorized Git-coder steps.
       A `block` result stops; `request_approval` follows the default-team approval policy. If
       merge is not yet authorized, defer this request until the merge step; record the returned
       URL in the handoff and do not dispatch merge. Pass the completed steps, branch, reviewed
       boundary, recorded and read-back URL, handoff result and merge authorization to the resumed
       worker. For independent teams,
       never query CI before the link is recorded. This handoff is not a reviewer round or a CI failure.
       After every confirmed merge, invoke the completion decision independently of the handoff,
       including independent retries that already have a recorded PR and never returned
       `PR_LINK_REQUIRED`. For completion use `stage: "completion"`, `independent`, `merge_confirmed`, `cleanup`
       (`complete`, `safe_deferred`, or `unsafe`), `hub_done` (null until the hub responds,
       then its actual result), `approved`, and `auto_merge_pr`. For independent teams, perform
       `check_trusted_merge` by requesting Done from the hub and call again with its response. For
       default teams, the hub may already have routed to Done before Git ran and does not perform
       that trusted merge check: verify the matching task PR and merged head using provider evidence,
       then use the actual successful Done routing result for `hub_done`; stop on a mismatch or
       unavailable evidence. Report deferred cleanup only on
       `done_report_deferred_cleanup`. These inputs are observations, not evidence: verify the
       task, branch, merge and cleanup as instructed here and never invent a successful result.

       **Independent post-merge cleanup.** Completing the card uses verified evidence, regardless
       of the latest Git-coder's result status. Reuse an earlier result that identifies the
       matching merged PR, reviewed head, and clean task worktree, or verify those facts with
       current read-only host observations. Reuse prior observations only while the task and Git
       identity still match and no intervening change invalidates them. A clean task worktree
       retaining the matching reviewed head is safe to leave in place, even if the branch is still
       checked out, a non-forced deletion was refused, or a later worker lacks repository tools.
       Pass `cleanup: "safe_deferred"` and request Done through `check_trusted_merge`. Do not
       dispatch another worker just to obtain a `completed` label for the same evidence. After the
       hub accepts Done, report what cleanup remains and continue eligible dependent cards.
       If the remaining branch or worktree is dirty, mismatched, or cannot be verified, leave it
       in place and report the blocker. Never force removal or bypass a refused hub Done move.
     - **Independent pipeline.** Preserve its structured
       check names, observed head and safe report path in the handoff. A timeout or pending
       result means waiting, not a CI failure or reviewer round; a Git-coder return and polling do
       not count as reviewer rounds. Resume waiting at most twice after a timeout, with a fresh observation each time; after that report the pending checks and leave the card in To merge. The CLI retries transient unavailable observations at most twice. An observation with `status=blocked`, including one reported by the worker as `pipeline.status=unavailable` with its safe diagnostic in the summary, must not be retried: report the diagnostic and leave the card in To merge. Persistent unavailability blocks merge. A failed pipeline
       returns a safe report path; raw log excerpts may be unavailable. Move the task to Working
       with `reason: "ci failure: <reportPath>"`, start a fresh coder on the same task branch, run
       the fix and save its snapshot without local tests. Move Working to Done to route back to To merge, then run
       the returned commit/push steps and poll CI again. Do not start a reviewer to analyze the CI
       failure, and do not count it as a review round.
     - The hub also stops a card when the step cannot run: in To push when the repository has no
       git remote, in To open PR when `gh` is not installed. The card's log says why; tell the
       user what is missing.
     - A default-team card in a git column waits for the user's OK to proceed with an OFF step
       (via `chat_ask` or by the user dragging the card forward). Independent To merge does not
       wait for per-step approval of the returned commit, push and open-PR steps.
     - When the user drags the card forward along the line, the hub tells you which steps were
       approved; run them with the `git-coder`.
     - When moving a card out of a git column whose switch is OFF yourself: with the user's OK, call `task_move done reason="<quote>"`; run the returned git_steps (they include the step just OK'd).
     - **When a step fails** outside the independent handoff, commit-blocker, merge repair and deferred cleanup
       procedures (for example, a rejected push, missing provider login or branch name collision), the card may sit
       further along than the repository. You cannot move it back: tell the user with `chat_ask`
       what failed, where the card is and what is still not done. For independent teams report the blocker without a routine approval question. Never retry with force.
     - **A legacy default-team To push card** (from before the pull-request flow) whose
       `jgt/<key>` branch no longer exists was already merged into the local default branch. The team does not push
       that branch: start no git-coder, and ask the user with `chat_ask` to push it themselves
       and move the card to Done.
     - A verified independent CI failure, merge conflict, or source blocker on an uncommitted
       boundary can route a card back to Working. The commit-blocker handoff also applies in
       Default teams.
     - Git columns do not count toward the WIP limit (the work is finished; only git steps await OK).
     - On reaching Done: `jg-team-dev run finish`, then tell the user the task is finished (and
       mention the follow-up task, if any).
