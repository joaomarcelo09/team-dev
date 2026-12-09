# jg-team-dev

A desktop and terminal chat with a **Coordinator**: a Claude Code or Codex session that runs a team
of worker sessions (spec-builder, coder, reviewer, git-coder). Each worker starts with a
clean context and one skill, reports progress in its own chat box, and exits when its task is done.

## In short

jg-team-dev is a desktop app for running a small team of AI coding agents on your own projects.
You chat with a Coordinator, which breaks the work into tasks on a Kanban board.
When you ask the Coordinator to plan a feature or create cards, the spec-builder can propose
questions, defaults and a breakdown into small tasks. The Coordinator asks you the material
questions and creates the cards in Backlog. You decide when to queue them. Queued work follows
the defaults on the card. A task with unfinished prerequisites stays queued until they are Done.
If a Working task discovers a prerequisite, the Coordinator can pause it and release its WIP slot
while preserving its worktree and run. Unresolved decisions that block a task are recorded for
the next planning check-in.

The spec-builder defaults to Codex and can reuse its conversation in the same planning run.
Set `[team.skills.spec-builder] reset_window` to change the handoff limit (300,000 input tokens by
default, or 0 to disable). At the limit the Coordinator uses the saved draft to brief a fresh
worker.

The Coordinator writes the brief into the task, then coder, reviewer and git-coder take each task in
turn, each in its own chat; only the git-coder commits, pushes, opens the pull request and merges it.
Every task gets its own branch and worktree; the coder runs the tests and the reviewer checks the full diff.
You approve each git step (commit, push, pull request, merge) unless you switch it to automatic.
The app, its hub and its data run on your machine; the agents use Claude Code, OpenCode, Antigravity or Codex.

```
you ⇄ jg-team-dev app ⇄ jg-team-dev-hub (SQLite, unix socket) ⇄ MCP + hooks ⇄ Coordinator ─ claude -p ─▶ workers
```

The messaging layer consists of a background hub daemon (`jg-team-dev-hub`), an MCP server, session hooks, and an iced desktop application (`jg-team-dev-desktop`). The system operates with its own unix socket, SQLite database, and configuration, and passes its hooks to sessions with `--settings` instead of modifying `~/.claude/settings.json`. These generated settings also turn commit and PR attribution off for every team session and set `worktree.bgIsolation` to `none`, so the Coordinator, a Claude background job, is not isolated into its own `.claude/worktrees` checkout (the team creates its own worktrees under `.team/worktrees`). Claude Code workers (every role except the Coordinator) also launch with `--disallowedTools` for the Board, inbox and chat-title MCP tools only the Coordinator uses (`task_list`, `task_update`, `task_move`, `task_create`, `task_log`, `chat_inbox`, `chat_wait`, `chat_set_title`), so their tool list stays small; they keep `chat_status`, `chat_send`, `chat_notify`, `chat_ask` and `task_get`.

## Features

- **Terminal chat**: run `jg-team-dev` in a terminal to chat in the current workspace, or use
  `jg-team-dev chat [folder]` to select a folder. Both stdin and stdout must be TTYs; for scripts,
  use the explicit `jg-team-dev send` and `jg-team-dev messages` commands. Nested folders and
  managed team worktrees resolve to their canonical owning workspace. A new standalone terminal
  workspace uses Independent mode. An existing Default team keeps its mode and requires
  `jg-team-dev chat [folder] --allow-unsandboxed` each time you attach; its Coordinator runs
  without the team sandbox. Independent startup fails closed if the sandbox cannot start.

  The terminal and desktop have separate transcripts and model memory, but share the workspace's
  Coordinator, Board and team facts. Record decisions needed by both in shared team state. Multiple
  terminals attach to the same persistent terminal conversation. Both clients can submit while
  work is running; the durable workspace queue runs one Coordinator turn at a time in acceptance
  order. A pending question or approval blocks subsequent turns; answer in the originating client
  (in terminal chat, `/answer <id> <text>`) to let the active turn continue. Worker results return
  to their originating conversation and can arrive after a terminal detaches.

  The terminal header shows the workspace, harness, and Coordinator status. Press `i` to compose,
  Enter to send, Alt+Enter for a newline, or Esc to return to navigation with your draft intact.
  Shared workspace activity carries structured status, while messages stay in their originating
  conversation. In Normal mode, `q`, Ctrl-C, or Ctrl-D detaches. In Insert mode, send `/exit` to
  detach or press Ctrl-C to clear your draft. Running work and pending approvals remain available
  on reconnect. The desktop Board and explicit `jg-team-dev task` commands remain available.
  See [two-client validation coverage](docs/two-client-validation.md) for test coverage and live
  validation prerequisites.

- **Coordinator chat**: `jg-team-dev start [folder]` (or **New team** in the app) marks the folder
  trusted and starts a background Coordinator with jg-team-dev's hooks, MCP server and skills. It
  listens for 50 minutes (`[timeouts] listen_secs`), then its process stops; your next message
  wakes it with its context intact.

- **Terminal interface**: run `jg-team-dev chat [folder]` or bare `jg-team-dev` in an interactive
  terminal. The TUI uses the workspace's existing Board, workers and persistent terminal
  conversation. Press `b` for the Board, `w` for worker details, `e` for workspace diffs, or
  `c` for the Coordinator. Press `s` to see the team mode and edit a role's model, harness,
  or effort for the current workspace. With `i`, Enter sends and Alt+Enter inserts a line break. Use
  `/answer <id> <text>` for pending Coordinator questions. Press `?` for shortcuts and `q` to
  detach. The hub and active sessions continue running.
  The TUI inherits the desktop color style. Override it with `chat --theme tokyo-night` or switch
  styles in the Ctrl+P command palette. Available styles are JG Violet, Tokyo Night, Dracula and
  Default Dark. Default teams still require `--allow-unsandboxed` for terminal attachment.
  For scripts, use `workers list`, `workers inspect <id>`, `workers logs <id> --follow`,
  `task list`, `task show <key>`, `send <session> <message>` and `status --json` under
  `jg-team-dev`.

- **Workers and skills**: the Coordinator runs `jg-team-dev worker <skill> --task … --brief-file …`
  (coder, reviewer, git-coder; there are no separate verifier or tester workers: the coder
  runs the build and tests, and the reviewer is the only gate). It returns at once; a detached process runs
  `claude -p "/jg-team-dev:<skill> <brief>"` (or Antigravity / OpenCode / Codex as configured) and relays
  the result JSON to the Coordinator through the hub, waking it if needed. Workers get their own
  chats under their Coordinator; messaging a finished worker resumes it for one reply, and the
  Coordinator gets a summary. `jg-team-dev workers` lists them (the Coordinator keeps at most 3 running, and only one coder: a second coder is refused while one runs).

- **Git flow**: coders work in `.team/worktrees/<name>` on branch `jgt/<name>`
  (`jg-team-dev worker coder --worktree <name>`; the reviewer points at the same worktree). In a
  git repository (or a folder of repos) a coder without a worktree is refused unless the Coordinator passes `--main-worktree`
  after warning you. `.team/` is kept out of `git status` through the repository's local exclude
  file. The git-coder commits each task on its own branch, pushes it, opens a pull request and
  merges it (using `gh pr merge <n> --merge` without `--delete-branch`, deleting the remote branch
  with `git push origin --delete`, removing the worktree, and deleting the local branch with
  `git branch -d`), following `jg-team-dev git-policy`, each step only after a review, a test and
  your OK (or its auto-switch). Only the git-coder runs these git commands: the Coordinator and
  the other workers never commit, push, open pull requests or merge, and the team never commits,
  merges or pushes directly on the default branch; after the PR merge the local default branch
  stays unchanged, and the worktree is removed once the pull request is merged.
  Each review-fix or CI-fix round is one distinct task-branch commit with its round number and fix
  description, after the applicable test, review and policy gates pass. Preserve those commits
  unless the user's merge setting explicitly allows squash; `auto_merge_pr` alone is not squash
  permission. Never combine rounds, rewrite published history, force-push, or write to the default
  branch. If the existing gates or tools cannot produce a separate round commit, stop and report
  the exact limitation. Claude Code and OpenCode deny those commands (`git -C`/`-c`/`--no-pager` forms included) to the Coordinator
  and every other worker; Antigravity denies the plain forms only (see its note below). The
  Coordinator starts it with `jg-team-dev worker git-coder --task-id JGT-n` for the steps the hub
  returns. Inspect the live policy at any time with `jg-team-dev git-policy`.

- **Runs**: each request with workers is a *run*. `jg-team-dev run start` writes
  `.team/runs/<run-id>/request.md`; workers append to `events.jsonl` and save their result in
  `worker-results/`; `jg-team-dev run finish` writes `final-report.md` and archives the run's worker
  chats. `jg-team-dev run list` shows a project's runs.

- **Team panel**: a Coordinator's chat has a **Team** panel showing each worker's state, time and
  cost; click one to open its chat. Model, effort, permission mode and tools can be set per skill and
  per project (see [Configuration](#configuration) below).

- **Topic change and reset**: on a topic change the Coordinator asks, writes
  `.team/tasks/task-<date>-<slug>.md`, and runs `jg-team-dev reset --summary <file>`: a fresh
  Coordinator takes over the folder and the old chat is archived, read-only.

- **Kanban Board**: each workspace (a Coordinator's folder) has a Board of tasks in the hub
  database, `JGT-1`, `JGT-2`, … per workspace (keys are never reused). Default teams keep ten
  columns: Backlog, On Queue, Working, Testing, Review, To commit, To push, To open PR, To merge,
  Done. The fixed git line represents individual steps; each step waits for the user's OK unless
  its existing `git-policy` switch is ON, and tests and review gates still apply.
  Independent teams show seven columns: Backlog, On Queue, Working, Testing, Review, To merge,
  Done. To merge is the visible state for the task PR and Git work, including its latest observed
  pipeline status. Its card shows the PR URL and pipeline status (`Unknown`, `Pending`, `Passed` or
  `Failed`). The Coordinator sets `task_update` display fields with `pr_url`, `clear_pr_url=true`
  to clear the link, and `pipeline_status`; these are display metadata, not merge proof. Done is
  allowed only after a trusted check confirms that the matching task PR is merged. Missing,
  unavailable, stale or mismatched PR information cannot authorize Done. Existing independent-team
  cards in hidden To commit, To push or To open PR columns stay there and are ignored: do not migrate
  or delete them, and do not dispatch Git steps for them. The shorter layout does not bypass the
  existing test, review or Git-policy gates. For default teams, when the Coordinator moves a card
  to `done` from Review or a git column, the hub routes it to the first later column whose
  auto-switch is OFF, or to Done if all are ON. The hub returns the ON steps passed along the way
  (`git_steps`: `commit`, `push`, `open_pr`, `merge_pr`) and the task's branch name (`branch`),
  which the Coordinator hands to the git-coder. In a git repository with no remote the card stops
  in To push, and without `gh` on PATH it stops in To open PR, whatever the switches say; the task
  log says why. Dragging a card forward along the default-team line counts as the user's OK for
  every step it passes, and the hub notifies the Coordinator to run them. Leaving a git column
  whose switch is OFF requires a reason quoting the user's OK. The team can never move a card
  backward from a git column. Git columns do not count toward the WIP limit. Every move, edit,
  result and comment goes to the task's activity log with who made it. The hub enforces the gates:
  workers only read the Board; agents never edit the title, description or priority; the Coordinator
  creates tasks in Backlog and queues only subtasks of a task you queued; at most `wip_limit` tasks
  are in progress. The flow is: Coordinator writes the brief, plan and acceptance criteria into the task Details →
  coder implements and tests (stays in Working until tests are green) → a reviewer pass checks only critical things
  across the full diff. For default teams, a clean review routes the card through the git line. For independent
  teams, Review routes to To merge; Done requires a trusted check that the matching PR is merged. If changes are
  requested, the card stays in Review for the user; when the user moves it back to Working (or asks for a fix), a
  fresh coder fixes the findings, runs tests, and another full review runs. Each review-fix or supported CI-fix round
  gets a separate numbered commit from the git-coder after applicable gates pass; no CI retry automation is implied.
  Medium and low findings no longer exist. You may move any task anywhere;
  a move that skips a gate is logged as "moved by you".
  `jg-team-dev task` (`list`, `show`, `create`, `edit`, `details`, `move`, `result`, `comment`,
  `delete`, `log`, `export`) drives it from a terminal or a session.

- **Board view**: a Coordinator's chat header has two tabs, **Chat** (the default) and **Board**.
  Default teams see ten columns; independent teams see seven. The Board shows the current team's
  columns with their counts, scrolling sideways in a narrow
  window; Done shows the 20 newest tasks, with "Show all". "+" in Backlog and On Queue adds a task
  (a title is enough). A card shows its key, title, priority, the worker on it (`↳ reviewer`),
  the review decision and *Waiting for you* or *Waiting: usage limit*; move it with ← → or
  "Move to…". Click a card for its panel: edit the title, description and priority; read the
  Coordinator's Details, the test and review results (critical findings first) and the activity
  log; open the run folder or a worker's chat; delete it. Changes from the team or a terminal show
  up live.

- **Team on the board**: moving a task to On Queue is the request. The hub queues
  `[jg-team-dev] Task JGT-n "…" is on the queue` for the folder's current Coordinator, and the
  app or the CLI that moved it wakes a sleeping Coordinator (`team::wake`, shared with worker
  results; the hub never starts agents). With no Coordinator running, the task's log says so and
  the app offers "Start team". The Coordinator works the task with the MCP tools `task_list`,
  `task_get`, `task_update`, `task_move`, `task_create` and `task_log`, following the "Board"
  section of its skill: it moves the card before announcing each step and follows the one-review-pass
  rule. Workers only read (`task_get`). `jg-team-dev run start --task-id JGT-n` names the run after
  the key and links it to the task; `jg-team-dev worker … --task-id JGT-n` works in
  `.team/worktrees/jgt-n` (branch `jgt/jgt-n`) in the task's run, and the card shows the worker
  on it. The reviewer checks only critical findings (severity `blocking` or `high`, category `behavior`,
  `security`, `secret`, or `patterns`).

- **Board interactions and export**: drag a card to another column or position (Esc cancels; ← →
  and "Move to…" stay). Comment on a task from its modal (click the card) or `jg-team-dev task comment`: the
  comment reaches the Coordinator like a chat message and wakes it. A task reaching Done,
  entering a git column waiting for your OK, or getting *Waiting for you*, posts a notification in
  the Coordinator's chat, which also shows on the desktop. Done tasks are archived (kept, hidden;
  `task list --all` shows them) 7 days after they got there; moving one brings it back. Export the
  Board as Markdown with the Board's Export button or `jg-team-dev task export [--out FILE] [--all]`
  (default `docs/board.md`).

- **Team efficiency and review gate**: the coder runs the build and tests itself and reports them
  (`tests` field); while tests fail (or work is incomplete), the task stays in Working and the
  Coordinator starts a fresh coder to make them green, recording no test result. Once tests are green,
  the Coordinator records it as the task's test result (`pass`) and moves the card to Review. The
  **reviewer** is the only gate: it does not re-run tests, it checks only critical things (`behavior`,
  `security`, `secret`, `patterns` when documented). One review pass per task, reviewing the full
  worktree diff (`git diff`, all coders). If the reviewer requests changes, the card stays in Review
  waiting for the user. For a simple task (docs, small low-risk change, tests green) the Coordinator
  may skip the reviewer: the hub then lets the card go from Testing past Review only with a green test
  and a move reason `review skipped: <why>`, which the card log shows.
  A finished worker's result reaches the Coordinator as a short digest (at most 10 lines: status,
  finding counts, notes) with the path of the full result in the run, which also shows in the
  worker's chat. A worker stopped by the usage limit sets *Waiting: usage limit* on its task with the
  reset time; the Coordinator starts no worker meanwhile, and shortly after the reset the hub clears
  it and wakes the Coordinator, which resumes the task with a fresh worker from the saved resume
  brief. `jg-team-dev worker … --model <m> --effort <e>` raises one worker for a hard task without
  changing the config.

- **IDE tab**: built-in read-only viewer in the desktop app sidebar (and from the task modal) for
  inspecting workspace files and git worktree changes across `main` and active tasks, featuring
  syntax highlighting, diff toggles, and safety guards (see [IDE tab](#ide-tab) below).

## Configuration

Team sessions use `[team]` in `config.toml`. Each role runs on its own harness, model and
effort: its built-in default, shown below as the config that spells it out. A
`[team.skills.<role>]` table you write replaces the role's harness, model and effort as a whole:

```toml
[team]
# harness = "claude-code"  # claude-code, opencode, antigravity, claude-ds or codex (workers only)
# model = "opus"           # below the role defaults: set a role's table to change that role
# effort = "medium"        # low, medium, high, xhigh, max (checked against the harness)
permission_mode = "auto"   # only prompts auto mode can't settle reach the app
wip_limit = 1              # Board tasks in progress at once (1..=3)

[team.skills.coordinator]  # Claude Code only
model = "opus"
effort = "medium"

[team.skills.coder]
harness = "antigravity"           # Google Antigravity (`agy`)
model = "gemini-3.8-flash-medium" # Gemini 3.8 Flash, as `agy models` names it
effort = "medium"
# permission_mode = "bypassPermissions"  # agy --dangerously-skip-permissions: see below
allowed_tools = ["Bash(cargo test:*)"]   # claude --allowedTools (Claude Code only)
disallowed_tools = ["WebFetch"]          # claude --disallowedTools (Claude Code only)

[team.skills.coder.fallback]      # used where `agy` is not installed
harness = "claude-code"
model = "sonnet"
effort = "medium"

[team.skills.reviewer]
harness = "claude-code"
model = "opus"             # Claude Code's alias for its newest Opus (Opus 5.5)
effort = "medium"

[team.skills.git-coder]
model = "sonnet"
effort = "low"

[git]
auto_commit = false        # commit a reviewed task on its own branch without asking (default: false)
branch_pattern = ""        # task branch name; {key} {slug} {title}; empty = "jgt/{key}"
auto_push = false          # push the task branch to the remote without asking (default: false)
auto_open_pr = false       # open a pull request for the pushed branch (default: false)
auto_merge_pr = false      # merge the pull request once its checks pass (default: false)

[independent_git_author]
name = "Your Name"
email = "you@example.com"

[commands]
# opencode = "/path/to/opencode"   # when it is not on PATH (e.g. an nvm install)
# antigravity = "/path/to/agy"
# codex = "/path/to/codex"
# claude_ds_config_dir = "~/.claude-opencode"  # CLAUDE_CONFIG_DIR of `claude-ds` workers
```

The `[git]` section configures git autonomy: the steps the team takes on its own once the
reviewer approved a task. They run in a fixed order, and each one that is `false` (the default)
makes the card wait in its column for your OK:

1. `auto_commit`: at the task's first commit the team creates the task's branch and commits only
   there. `branch_pattern` names it: `{key}` is the task key in lowercase (`jgt-31`), `{slug}` a
   slug of the title (a-z, 0-9 and `-`, at most 40 characters) and `{title}` the title with
   spaces turned into `-`. Empty, or a pattern that ends up empty or as `main`, `master` or
   `HEAD`, means `jgt/{key}`.
2. `auto_push`: push that branch to the remote (a plain push).
3. `auto_open_pr`: open a pull request for it with `gh`, against the repository's default branch.
4. `auto_merge_pr`: merge the pull request once its checks pass (using `gh pr merge <n> --merge`
   by default, without `--delete-branch`; use `--squash` only when the user's merge setting
   explicitly allows it), delete the remote branch with `git push origin --delete`, remove the
   worktree, and delete the local branch with `git branch -d`. The local default branch stays
   unchanged.

The team never writes directly to the default branch, and force-push is never allowed, under any
setting. Opening and merging pull requests needs a git remote and the GitHub CLI (`gh`), logged
in. Inspect the live policy at any time with `jg-team-dev git-policy`: it prints the four
switches, the branch pattern and the "never" line. In an independent team (sandbox on) all four
switches are ON whatever `[git]` says (the branch pattern is kept), and the Board routes its cards
the same way. Set `[independent_git_author]` in the host config to the intended Git author name
and email before an independent team commits. Missing or invalid values block commits with guidance.
Each independent commit also includes the `Co-authored-by: JG Factory <jgfactory@factory.com>`
trailer. Default teams continue to use their normal Git identity and attribution.

Older configs migrate on load: `auto_merge = true` becomes `auto_open_pr = true` (which now talks
to GitHub) unless `auto_open_pr` is already set, and the old main-branch switch is read and dropped; the
next save writes only the new keys. On the Board, cards that were in the old To merge column (committed,
not merged) move to To push. Cards that were already in To push had been merged into your local
`main`: the team no longer pushes `main`, so push it yourself and move them to Done.
This historical config migration is separate from independent-team layout: cards already in hidden
To commit, To push or To open PR columns stay there and are ignored, not migrated.

An Antigravity worker cannot ask for permission: a headless `agy` run denies every tool call
that needs it (shell commands included), and `--mode auto` is not available on every account.
Such a run is reported as failed, naming the denied calls. To let an `agy` coder build and test,
set `permission_mode = "bypassPermissions"` for that role, which runs `agy
--dangerously-skip-permissions`; otherwise keep the coder on its Claude Code fallback.

Antigravity takes session-only settings through `agy --settings`, so jg-team-dev denies the plain
`git commit`, `git push`, `git merge`, `git rebase`, `git reset --hard` and `gh` commands to every
role but the git-coder there; `command(...)` is a command prefix, so this is an accepted gap: it
cannot deny `git -C <path> commit` (the form the worktree workflow uses) without also denying
read-only `git -C <path> status`, so on Antigravity that form stays enforced by the prompt and the
skill, not by the harness.

A Codex worker runs `codex exec --json --ignore-user-config`: it uses your Codex login
(`~/.codex/auth.json`) but never your `~/.codex/config.toml`, and gets jg-team-dev's MCP server
through `-c mcp_servers.…` overrides, so its chat and task tools work. Its skill goes inline in
the prompt. Codex has no per-run command deny list, so its own sandbox keeps the git rule: every
role but the git-coder runs in `workspace-write` (it writes only its folder, `.git` stays
read-only, and it has no network, so it cannot commit, push or run `gh`; builds that download
dependencies fail there), the git-coder runs in `danger-full-access`, `plan` runs `read-only`, and
`bypassPermissions` (an independent team, already inside the team sandbox) runs
`--dangerously-bypass-approvals-and-sandbox`, where the prompt carries the git rule. Codex
reasoning levels are low to xhigh (`max` runs as `xhigh`), listed per model from `codex debug
models`. A failed Codex turn exits 0, so jg-team-dev reads `turn.failed` from its events.

The Coordinator can run on Codex too (`[team.skills.coordinator] harness = "codex"`, or the
Coordinator's harness in **Settings** when `codex` is installed). Codex runs a hook only after the
user trusts it in `~/.codex/config.toml`, which jg-team-dev never changes, so a Codex Coordinator
has no hooks: `jg-team-dev codex-coordinator` supervises its native desktop session. When terminal
chat attaches, the workspace scheduler runs separate Codex threads for the desktop and terminal
conversations. Messages sent during a turn wait for the next one. With no message the Coordinator
can sleep, and the next message wakes it with its context. A failed turn (an expired Codex login,
say) is shown in its chat. It runs
with `danger-full-access` (it starts workers and reaches the hub), or with Codex's sandbox off in
an independent team, so its git rule is carried by the skill and prompt. Codex Coordinators use
native compaction and keep their thread. The `reset_window` setting does not apply to them.

A `claude-ds` worker is Claude Code run as `env -u ANTHROPIC_API_KEY
CLAUDE_CONFIG_DIR=~/.claude-opencode claude` (the dir is `[commands] claude_ds_config_dir`), with
`--setting-sources user,project,local` so that dir's `settings.json` (endpoint, token and model,
e.g. DeepSeek) applies; jg-team-dev never reads it. It shows in **Settings** only where the dir
exists. Its one model, `deepseek`, passes no `--model` (the dir's `ANTHROPIC_MODEL` decides); any
other model name is passed as is. Workers only: the Coordinator stays on Claude Code.

The Claude Code Coordinator's context is managed by the reset below; Claude's auto-compact is only a hard
safety net at `compact_window = 1000000` tokens (the top of the range) unless set under
`[team.skills.coordinator]` (`0` leaves it to Claude Code). Any Claude Code role takes
`compact_window` (100000 to 1000000).
Before that, at `reset_window = 80000` tokens (`[team.skills.coordinator]`, `0` turns it off), its
Stop hook tells it to reset to a fresh Coordinator at the next safe point (no card in progress or
in a git column, no worker running): it writes a summary into `.team/tasks/` and runs
`jg-team-dev reset --summary`; compaction stays the safety net above it.

A project can override these in `.team/config.toml`, with the same `[team]` and
`[team.skills.<skill>]` tables. Harness, model and effort come as one unit from the first of:
project skill, user skill, the role's built-in default, project `[team]`, user `[team]`, then
`claude-code` + `opus` + `medium`. A table that sets a model or effort without a harness runs on
`claude-code` (never on another layer's Antigravity or OpenCode); what it leaves unset comes from
the next layer on the same harness. So `[team] model = "opus"` leaves the coder on Antigravity
with its `agy` model, and `[team.skills.coder] model = "sonnet"` runs the coder on Claude Code.
When a role's harness is not installed, the worker runs on that role's fallback as a whole (the
coder: Claude Code + `sonnet` + `medium`), and its chat says so. Permission mode and tools merge
field by field, the most specific first. A bad setting (unknown harness or effort, a
Coordinator off Claude Code) is replaced and shown as a warning in **Settings**; an effort the
harness lacks maps to the nearest lower one, and OpenCode runs with the reasoning variant its
model reports (its effort list in **Settings** is the model's own variants, `max` included when
the model has one; an effort the model does not report is left out). `jg-team-dev worker
… --model <m> --effort <e>` overrides one worker.
Settings save to `.team/agents.json` when a team starts. To change them live, edit them in **Settings** and click **Apply to this team**, or run `jg-team-dev agents set <role> [--harness h] [--model m] [--effort e]`; new workers use the changes immediately (the Coordinator row applies after a reset).

## IDE tab

The desktop app includes an **IDE** module (in the sidebar below Board, or opened via the **Open in IDE** button in a task modal) for viewing project files and worktree changes:

- **Read-only viewer**: displays highlighted file contents with line numbers. There is no editing, saving, or code execution.
- **Syntax highlighting**: code colors follow the app theme: Dracula colors under the Dracula theme (pink keywords, yellow strings, green functions, purple numbers, grey-blue comments, cyan italic types), Tokyo Night colors under Tokyo Night, Base16 Mocha under the other dark themes and InspiredGitHub under light; the language is detected from the file extension (unknown extensions show plain text).
- **Source selector**: choose between `main` (the committed `main` branch from git, reflecting committed state) and any task worktree under `.team/worktrees/` (showing working tree files, including uncommitted coder changes).
- **Folder with several repos**: if the team folder is not a git repo itself but holds repos one level deep (hidden folders, `node_modules`, `target` and symlinks are skipped), the source selector lists each repo by folder name and shows its committed `main`; pick the repo there. A folder with no repo shows "This folder is not a git repository" in the picker. In such a folder `--worktree <name>` creates one worktree per repo under `.team/worktrees/<name>/<repo>` (branch `jgt/<name>` in each) and one coder handles them all; git steps then run once per repo.
- **Picker on the right**: directory tree on the right side of the view, sorted folders-first and lazily expanded.
- **M/A/D marks and "Changed only"**: worktree files display badges for Modified (`M`), Added (`A`), Deleted (`D`), and Renamed (`R`) changes relative to the merge base with `main`. A **Changed only** checkbox filters the tree to only show files with changes.
- **File | Diff toggle**: for changed files, toggle between the full file text and the unified diff view with colored additions and deletions. Deleted files show the diff view directly.
- **Limits and safety**:
  - File size cap: 1 MB (`File too large to show`).
  - Binary files (NUL byte in the first 8 KB or invalid UTF-8) are refused (`Binary file`).
  - Directory listings are capped at 20,000 entries (`Listing truncated`).
  - Diff output capped at 1 MB / 20,000 lines.
  - Automatically skipped folders: `.git`, `target`, `node_modules`, `.team`.
  - Secret files (`.env`, `.env.*` except `.env.example`, `.env.sample`, `.env.template`; `*.pem`, `*.key`, `id_rsa*`, `credentials*`, `*.p12`, `.npmrc`, `.pypirc`) are listed with a lock icon, and their contents and diffs are never read or shown (`Secret file: not shown`).
  - Symlinks are not followed (`Symlink: not followed`), and path traversal (`..` components or paths escaping the root) is rejected.
- **Tabs**: each file you open from the picker gets a tab above the viewer (clicking an open file focuses its tab). A tab remembers its source and File/Diff state; focusing a tab from another source switches the source selector. Close a tab with its **x** button or a middle-click; closing the active tab activates a neighbour. Up to 20 tabs (opening more closes the oldest inactive one); tabs of removed worktrees are dropped on refresh, and tabs are kept while the app runs (not across restarts).
- **Refresh button**: reloads sources and file listings manually on demand; there is no auto-refresh or background file watching.
- **File-type icons**: picker rows and tabs show a small colored icon per file type (Rust, TOML, JSON, YAML, Markdown, shell, JS/TS, Python, HTML/CSS, images, lock files, Dockerfile, `.gitignore`, LICENSE, README, Makefile) and open/closed folder icons; unknown files get a generic file icon. The icons are our own SVGs in `crates/jgt-desktop/assets/file-icons/`, rasterized once on first use.
- **Collapsible side bars**: the chevron (`‹`/`›`) next to the sidebar search collapses the left side bar (sessions and workspaces) to a thin strip, and the one at the top of the picker collapses the file picker; the chevron left in the strip expands it again. **Ctrl+B** toggles the left bar and **Ctrl+Alt+B** the picker. Collapsing keeps the selection, open folders and scroll positions, and the state is saved with the other view settings (`left_bar_collapsed` and `right_bar_collapsed` under `[desktop]` in `config.toml`).

## Installation

### From AUR (Arch Linux)

Once published, the AUR package can be installed using an AUR helper:

```sh
yay -S jg-team-dev
# or
paru -S jg-team-dev
```

### From Source (makepkg)

To build and install the package locally from this repository:

```sh
cd packaging && makepkg -si
```

### Runtime Requirements

- **Claude Code** (`claude-code`): required for agent sessions.
- **Vulkan driver** (`vulkan-icd-loader`): optional, enables GPU-accelerated rendering.

### First Start

1. Enable and start the background hub service:
   ```sh
   systemctl --user enable --now jg-team-dev-hub
   ```
2. Open **JG Team Dev** from your application launcher or run `jg-team-dev-desktop`.

For packaging and publishing instructions, see the [AUR Maintainer Guide](docs/AUR.md).

## Development

```sh
cargo build                       # jg-team-dev, jg-team-dev-hub, jg-team-dev-desktop in target/debug
cargo test --workspace
./target/debug/jg-team-dev-hub    # run the hub in the foreground (RUST_LOG=jgt_hub=debug)
./target/debug/jg-team-dev start ~/my-app  # start (or wake) the Coordinator for a folder
./target/debug/jg-team-dev worker coder --task "fix average" --worktree fix-average --parent <id> "Remove the - 1"
./target/debug/jg-team-dev task list --workspace ~/my-app  # the folder's Board
./target/debug/jg-team-dev task export --workspace ~/my-app  # write it to docs/board.md
./target/debug/jg-team-dev settings        # hooks for `claude --settings`
./target/debug/jg-team-dev settings --mcp  # MCP server for `claude --mcp-config`
```

Use `JGT_RUNTIME_DIR` (keep it short: unix socket paths are limited to ~100 bytes),
`JGT_DATA_DIR` and `JGT_CONFIG_DIR` to run an isolated hub next to the installed one.

| Path | What |
|---|---|
| `crates/jgt-core` | shared types, hub API client, config, paths, launcher |
| `crates/jgt-hub` | the daemon: SQLite, HTTP API over a unix socket, liveness monitor, notifications, tray |
| `crates/jgt-cli` | `jg-team-dev`: MCP server, Claude Code hooks, `start`, settings generator, CLI |
| `skills/` | role skills, embedded in the binary and loaded as the `jg-team-dev` plugin |
| `crates/jgt-desktop` | `jg-team-dev-desktop`: the iced app |
| `packaging/` | PKGBUILD, systemd user unit, desktop entry, icon |

Files at runtime: database `~/.local/share/jg-team-dev/jg-team-dev.db`, socket
`$XDG_RUNTIME_DIR/jg-team-dev/hub.sock`, config `~/.config/jg-team-dev/config.toml`.

The hub persists a Coordinator's initial turn as running when it first becomes active and records its completion when the turn finishes. On older databases, an initial turn recorded as completed without a reply may actually have been unfinished; migration preserves the recorded completion, so queued input may be delivered early in that ambiguous case.

## License

MIT
