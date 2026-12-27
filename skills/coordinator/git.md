# Git

## Git and pull requests

Each implementation gets one branch. For a member, stop after the verified local review
boundary, request Done and confirm Approved. Preserve the worktree. Only the delivery card
may push, open a PR, run the merge flow or clean up. For an unchanged first integration
snapshot record the verified existing HEAD without a commit. The implementation reaches the default branch only through a pull
request: commit on the task branch → push that branch → open a pull request → merge the pull
request. **The team never writes directly to the default branch** or merges a task branch into it
locally; no setting changes that. After the PR merge, leave the local default branch unchanged.

The Board has eight columns including Approved between Review and To merge. After review,
the Review-to-To-merge move returns the authorized Git steps for delivery. To merge
holds the task's Git work and PR until the hub verifies the merge.

For a card, the Coordinator may set `task_update` display fields: `pr_url` records the
task PR link, `clear_pr_url=true` clears it, and `pipeline_status` records the latest observed
`unknown`, `pending`, `passed` or `failed` state (`pr_url` and `clear_pr_url` are mutually
exclusive). Use `unknown` if a status is unavailable or stale. These fields are display metadata,
not proof of merge. Done requires a trusted check that the matching task PR is merged; missing,
unavailable, stale or mismatched PR information cannot authorize Done.

Run `jg-team-dev git-policy` before dispatching Git work. Use the `git_steps` and `branch`
returned by the gated Review-to-To-merge move. A verified integration boundary already
has its commits, so expect push and open PR. Announce the steps
and use the bound task worktree. Merge requires the current `auto-merge-PR` policy to be ON or
the user's explicit approval. The reviewed head and required pipeline checks still apply.

Brief the Git-coder with the task id, worktree, branch, reviewed boundary and authorized steps
in order. For each child repository list its worktree and branch, including unchanged repositories.
Missing or ambiguous paths, branches or plans block Git work. Include the current policy or
explicit approval only when authorizing merge. Start it with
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
`Co-authored-by: JG Factory <jgfactory@factory.com>` trailer. PR bodies contain no attribution. Never add `Generated with` or
other Claude/model/tool attribution.

Never commit, merge or push on the default branch, never force-push (`--force`,
`--force-with-lease`, `+refspec`), never rewrite published history or delete branches the team did
not create. Treat `PR_LINK_REQUIRED` and bounded waiting as handoffs. Use the repair procedure
for a verified independent PR merge conflict and the same-round handoff for a source issue on
an uncommitted boundary. Report other Git failures with the completed steps and actionable
blocker.

Fresh Board task worktrees on the checked-out default branch use the fetched origin default when
it can fast-forward that local branch. The Git-coder refreshes the remote-tracking ref after a
verified PR merge. When a task needs a newer merged prerequisite, fetch the
trusted origin default branch using a fetch-only Git-coder on that task. Read the
prerequisite-integration action in the Git-coder skill. Dispatch it with
`jg-team-dev worker git-coder --task-id JGT-n --task "Fetch merged prerequisites" --brief-file <brief>`
while the task remains in its first Working cycle and no coder is active on that card. The
Git-coder can bind the worktree before a coder runs. In the brief list the affected worktrees
and instruct the Git-coder to run `jg-team-dev snapshot --task JGT-n --fetch-base`.
Use one `--worktree "<repository worktree>"` per affected repository for a multi-repository task.
This uses the Git-coder's trusted repository access even when SSH fails in the Coordinator or
coder session. Wait for the fetch result and verify the prerequisite merge commits are ancestors
of the returned full base commit ID in each repository. If a prerequisite has not merged yet,
follow the Board prerequisite flow. Report access failures from the Git-coder if the scoped fetch
also fails.

If a fresh worktree cannot be created because a Git LFS object is missing, start a task-linked
fetch-only Git-coder with `--cwd "<registered repository root>"`. Give it the verified origin
default commit and ask it to run `git lfs fetch origin <full-commit-id>` in that repository.
After that succeeds, retry the normal task worktree launch.

If the worktree has no snapshot yet, run `jg-team-dev snapshot --task JGT-n --begin`. With the
task still in its first Working cycle and no active worker, run
`jg-team-dev snapshot --task JGT-n --refresh-base <full-commit-id>`. For a multi-repository
task, select each affected repository with `--worktree "<repository worktree>"`. The branch must
be eligible for a fast-forward, with a clean index and no saved end snapshot. If there is unfinished
work, add `--keep-draft` to preserve unstaged edits and untracked files. The command stops before
the fast-forward when draft paths overlap incoming changes. It retains the original snapshot refs
and starts a new epoch in the same task cycle. If interrupted after the fast-forward, repeat the
same command with the same commit ID. Before dispatching the coder, verify the worktree's
actual `HEAD` equals the saved base and the commit named in its brief.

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
Git-coder to prepare the merge on that worktree with the verified default commit and the
configured independent Git identity scoped to the command. Use the merge-preparation command
in the Git-coder skill. If preparation stops before starting the merge, fix the reported cause
and dispatch a fresh Git-coder on the same Working card and run.
If the fetched default advanced before a merge snapshot was saved, use the same move to
Working with the new verified default commit. The refresh requires the original open PR head,
a clean task worktree, and no in-progress merge or attached worker. Preserve any local
resolution as evidence before ending its merge. Review and test the resolution for the newly
verified parent before saving another boundary.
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
same unfinished task cycle reuses that boundary. After each cycle's review is
recorded (including a review that requests changes), save its end boundary before moving the card
back to Working with `jg-team-dev snapshot --task JGT-n`. The snapshot records the exact tree; it
does not authorize a commit. For an explicit cycle number, pass `--round N`.

After the first completed review (approved or changes requested), and after each later review
that needs fixes, establish a review boundary before fixes or routing the first result. This is a
commit-only exception to the ordinary post-approval routing gate. It authorizes the Git-coder
to commit the saved reviewed boundary. The later Board move authorizes push and pull request
creation, and auto-merge policy governs merge.

Record the review result and save the immutable end snapshot first. Fetch `task_get` with
`boundary_round` for that completed review: use its current `cycle`, task id and bound `branch`.
Dispatch `jg-team-dev worker git-coder --task-id JGT-n --task "Commit the reviewed boundary only" --brief-file …`
with the task worktree, actual task branch, completed review round and decision,
snapshot plan, and an explicit commit-only instruction. The task
branch must match the bound branch returned by the boundary lookup; if it does not, stop and
resolve the mismatch before dispatch. Require the git-coder to report the full commit ID, task
branch and verified snapshot tree. The worker must use `jg-team-dev commit-boundary --task JGT-n
--worktree "<task repository worktree>" --subjects-file "<subjects-file>"`, with one scoped subject
per changed saved round. The command handles fresh plans, partially committed retries
and completed plans; do not use `git-flow` or pre-commit `--verify-commits` to select the path.
Do not move the card to a Git column for this action.

For a single repository, persist `task_update review_boundary={"task_id":"<id>","cycle":<cycle>,"round":<review round>,"branch":"<branch>","commit_id":"<full commit ID>"}`. For a multi-repository task, require a verified commit and tree for every repository and persist one record with `repositories` mapping each repository folder name to its full commit ID (omit `commit_id`). Include unchanged repositories and preserve distinct entries even when IDs are equal.
Read it back with `task_get` and `boundary_round=<review round>` and verify every field and repository. A missing, conflicting, wrong or stale record, failed commit, changed worktree, or mismatched branch stops the workflow with an actionable error.

For the next review, pass the previous findings and
`jg-team-dev snapshot --task JGT-n --worktree "<task repository worktree>" --diff --base-commit "<that repository commit_id>"` for each repository.
Verify the recorded commit is still the reviewed task-branch ancestor and corresponds to the saved
end tree before dispatch. A snapshot is not a commit boundary. Once the commit matches the saved
tree, the next coding round starts a new snapshot epoch; final fix commits remain distinct.

After the final review gate passes, if the boundary commit already contains all reviewed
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
applicable test, review and policy gates pass. Authorize an exact scoped subject for every
changed round in the Git-coder brief. For later rounds use `fix(scope): round N - description`,
including both the affected scope and the consecutive round number, such as
`fix(quest): round 2 - preserve quest progress`. If `commit-boundary` rejects only the subject
format, authorize a corrected subject and retry the same reviewed tree on the same card and run.
Keep committed earlier rounds intact. Never combine rounds, amend or rebase published commits,
or force-push. If the current gates or tools cannot produce a separate commit for a round, report
the precise integration limitation and stop. Do not assume JGT-120,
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
audit and reopens its boundary. Obtain a fresh review of the
corrected round against its original starting point. Save the corrected snapshot and ask the
Git-coder to retry with the same commit subject. When the refreshed review requests changes,
follow the normal review-fix flow.

If an actual secret may have been exposed, report the affected path and involve the user for
revocation or rotation. Findings in published PR history go through CI or incident triage.
Use the usual retry or escalation for Git setup, authorization, hooks requiring configuration,
and other blockers that a source edit cannot resolve.

## Git routing and completion

  7. **Git routing and completion.** Review routes to To merge. Dispatch one Git-coder for the
     returned commit, push and open-PR steps. The worker registers the PR and verifies the Board
     readback. Keep the card in To merge until the hub confirms the matching PR is merged.
     - In every delivery brief distinguish an absent URL, validated shortcut and numbered pin.
       Give the Git-coder the trusted host, repository, target, bound branch, worktree,
       saved epoch and ordered boundaries. For a pinned update supply the verified earlier
       published commit, saved chain and prior delivery evidence. Require these checks
       from the Git-coder within the separately authorized steps.

     - **PR discovery before publication.** Verify the task, authorized worktree, bound branch,
       trusted origin host and repository, configured target branch and current Board URL.
       Require local HEAD to equal the verified reviewed commit H. Compare full commit IDs only,
       never prefixes, subjects, timestamps, trees or merge commit IDs.
       Block on missing context or changed local HEAD.

       - Only an absent Board URL or exactly `https://github.com/<owner>/<repo>/pull/new/<branch>`
         for the trusted repository and bound branch permits unpinned discovery. A numbered URL
         pins that PR. Verify it directly by number and never drop, replace or switch the pin.
         Block on any other shortcut, malformed URL, failed lookup or conflicting recorded evidence.
         Require the pin to match both the numbered response and complete listing.
       - Even with a pin, use authenticated read-only queries to the trusted repository for every
         page of open, merged and closed-unmerged PRs on the exact head branch. On GitHub use
         paginated repository pulls with `state=all` and URL-encoded `head=owner:branch`.
         Never filter by base, use an implicit branch or open-only list, cap results or select
         the first or newest match. Only a successful complete query can establish absence.
       - Check each provider host, number, canonical URL, base repository and ref, source
         repository and ref, full head SHA and state against merge evidence. GitHub closed alone
         does not prove merged. Complete missing fields with numbered reads. Deduplicate identical
         observations by PR number. Block on contradictions, incomplete pagination or unresolved
         identity, SHA or state. Verify source independently of the filter. Exclude proven unrelated
         forks even with identical branch text. Never push to them or use them for reuse or Done.
         A pinned fork or ambiguous source blocks.
       - Query origin directly for the exact `refs/heads/<branch>` with `git ls-remote --refs origin
         "refs/heads/<branch>"`. Only successful empty output proves absence. Local tracking refs
         cannot establish remote state. A lookup failure always blocks. A remote SHA other than H
         blocks even a fast-forward except for the verified pinned update below.

       **Selection after all pages.** Exact means both repositories match origin, the base is
       the configured target, the head is the bound branch and the head SHA is H.

       - Block before mutation on multiple active PRs, conflicting exact candidates or any active
         origin branch PR against another target, even on a later page after an exact match.
         An unpinned open PR at another SHA blocks even if its head is an ancestor of H.
         Block on a merged origin branch PR at H with a different target.
         Block if any active or exact candidate differs from the pin.
         Block on a pin with wrong identity, a merged pin at another SHA or an unavailable pin.
       - A pinned or exact-H closed-unmerged PR blocks pending explicit disposition. Never reopen
         or replace it automatically. Unpinned confirmed merged or closed-unmerged records at
         other SHAs are inactive history. Ignore them for selection regardless of count. They
         never authorize reuse, registration, merge, cleanup or Done.
       - Unpinned with no relevant PR or only inactive history (including multiple merged PRs
         at other SHAs), follow these rules.
         - If the remote is absent, make the authorized plain task-branch push, then refresh
           discovery for authorized fresh creation.
         - If the remote already equals H, skip the push and refresh discovery for authorized
           fresh creation.
         In both cases, create only if the live remote equals H and no candidate or uncertain create remains.
       - For one exact open PR on any page, pinned or unpinned, require the live remote at H or block.
         Reuse its verified numbered URL without editing the body or creating a duplicate.
       - For one exact merged PR, verify the numbered record and reviewed boundary and report
         the already-merged identity. Never push, recreate a missing branch, open, reopen or merge
         again. Block for reconciliation unless task association and authorized registration
         with readback are verified. Only trusted hub acceptance permits Done.
       - Only for a pinned open PR awaiting an authorized reviewed CI fix, review fix or approved
         conflict repair, allow a plain fast-forward if the numbered PR and live remote both
         equal P, this task's independently verified published commit from its saved chain and
         prior delivery evidence, and H is its verified authorized descendant. All other identity
         and conflict checks still apply. Ancestry alone, unknown history, missing remote,
         divergence or provider disagreement blocks. Recheck immediately before push and require
         the same numbered PR and live remote at H afterward. Obtain fresh applicable CI for H.

       **Publication races.** Immediately before push, create, registration or merge and after
       publication, refresh the Board pin, trusted context, local HEAD, exact remote ref and
       complete discovery. Reuse a newly appeared unique exact open PR under the same checks.
       Stop on unexpected changes, conflicts or push rejection. Reads are not atomic. Keep
       ordinary push and provider guards. After a timeout, ambiguous create or duplicate response,
       repeat full discovery and numbered verification. Never blindly retry creation. If success
       remains possible without a unique verified result, report the uncertainty and block until
       resolved, including on later retries. After creation or reuse, recheck the numbered identity
       before authorized registration and readback.

     - When open-PR is authorized, include concise, sanitized evidence in the Git-coder
       delivery brief. Give the actual Board key and title, problem, intended outcome,
       supported rationale and relevant constraints or tradeoffs. Summarize the final behavior
       across all reviewed rounds from the task base, including review and CI fixes. Give
       actual checks and results, separating direct observations from reported results.
       Identify missing rationale, validation gaps and limitations. Exclude secrets, sensitive
       logs, private paths, prompts and worker metadata. Pass the evidence directly without
       referring the Git-coder to private plans or worker-result files.
     - With **Auto-merge PR ON**, include the current policy and explicitly authorize the
       merge step in the same Git-coder delivery brief. Tell it to merge the registered PR
       only after the reviewed head passes fresh provider checks. No checks means delivery is blocked.
       The Board's immediate `git_steps` covers the pre-merge steps. The Git-coder rechecks the
       policy and matching pipeline immediately before merging. Resume the same worker on
       bounded waits while its run is open.
     - With **Auto-merge PR OFF**, the Git-coder returns `awaitingManualMerge: true` once the PR
       is open, registered, and read back. The run closes for manual merge and the task stays in To merge. A later CI
       remediation or explicitly authorized merge uses a fresh run on the same task and PR.
       Require a fresh passing or no-checks observation before any authorized merge.
     - **PR handoff and completion.** Use `jg-team-dev git-flow`, passing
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
       A `block` result stops. On `leave_pr_open`, record the returned URL and close the run
       for manual merge. Pass the completed steps, branch, reviewed
       boundary, recorded and read-back URL, handoff result and merge authorization to the resumed
       worker. For independent teams,
       never query CI before the link is recorded. This handoff is not a reviewer round or a CI failure.
       After every confirmed merge, invoke the completion decision independently of the handoff,
       including independent retries that already have a recorded PR and never returned
       `PR_LINK_REQUIRED`. For completion use `stage: "completion"`, `independent`, `merge_confirmed`, `cleanup`
       (`complete`, `safe_deferred`, or `unsafe`), `hub_done` (null until the hub responds,
       then its actual result), `approved`, and `auto_merge_pr`. Perform `check_trusted_merge`
       by requesting Done from the hub and call again with its response. Report deferred cleanup
       only on `done_report_deferred_cleanup`. These inputs are observations. Verify the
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
     - Missing Git tooling or repository access blocks the affected step. Record the exact
       problem and move the card to Blocked after the worker finishes.
     - **When a step fails** outside the independent handoff, commit-blocker, merge repair and deferred cleanup
       procedures (for example, a rejected push, missing provider login or branch name collision), the card may sit
       further along than the repository. Record the completed steps, move the card to Blocked
       with the exact reason, and continue the other eligible cards in the plan. Never retry with force.
     - **Blocked branch reuse recovery.** Unrelated merged history alone is no collision.
       When authorized, verify it was the sole blocker from the activity log, blocked worker
       result, completed Git steps, previous column, saved review outcome and boundary,
       Board URL, branch and worktree binding. Never infer approval from round count.
       Exhausted review with outstanding changes is ineligible.
       Ensure the worker has corrected instructions via approved distribution or an explicit
       consistent recovery brief. Opening a PR does not update installed workers.
       Reactivate the original plan with its recorded cards if needed. Record the resolution
       evidence and use `task_move` to restore only the activity-log previous column (normally
       To merge). Start a fresh run on the same card and worktree. Preserve completed review,
       round count, commit receipts and fix boundary. Do not reset review, replace the card
       or rerun coding for this issue.
       Dispatch a fresh Git-coder with the original approved evidence and only remaining
       authorized steps. Require `jg-team-dev snapshot --task JGT-n --worktree "<worktree>" --verify-commits`,
       matching saved epoch, ordered boundaries, bound branch and exact local HEAD. Reuse
       verified commits without recommitting, amending, rebasing or renaming the branch.
       Repeat full discovery above including Board URL and live remote, selection, registration
       and readback. Preserve manual handoff or separate merge authorization and fresh CI gates.
       Stop and report any failed check precisely.
     - A verified CI failure, merge conflict, or source blocker on an uncommitted boundary can
       route a card back to Working.
     - Git columns do not count toward the WIP limit (the work is finished; only git steps await OK).
     - On reaching Done, use `jg-team-dev run finish` if the current run is open. Report the
       confirmed merge and any follow-up tasks.
