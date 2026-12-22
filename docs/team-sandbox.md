# Team sandbox (independent mode)

Design for running a team's Coordinator and workers with `--allow-everything` inside one small
[bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`) sandbox per team. The sandbox makes
"allow everything" acceptable: the blast radius is the project folder, not the user's home.

## Goals and non-goals

- Goal: a team of type *independent* runs without permission prompts, safely.
- Goal: as little code as possible. The sandbox is one function that builds a `bwrap` command line.
- Non-goal: our own namespace, mount or `pivot_root` code, scratch worlds or teardown logic.
  Everything lives only as long as the process (`--die-with-parent`), except one per-team folder
  of harness session state (see [Harness session state](#harness-session-state)).
- Non-goal: container images or a daemon (no Podman or Docker).

## Command line

```
bwrap \
  --unshare-all --unshare-user --disable-userns --assert-userns-disabled \
  --share-net --die-with-parent \
  --ro-bind /usr /usr \
  --symlink usr/bin /bin --symlink usr/lib /lib --ro-bind-try /lib64 /lib64 --symlink usr/sbin /sbin \
  --ro-bind /etc/resolv.conf /etc/resolv.conf \
  --ro-bind /etc/ssl /etc/ssl \
  --ro-bind-try /etc/ca-certificates /etc/ca-certificates \
  --ro-bind /etc/passwd /etc/passwd --ro-bind /etc/group /etc/group \
  --proc /proc --dev /dev --tmpfs /tmp --tmpfs "$HOME" \
  --bind "$PROJECT" "$PROJECT" \
  --bind "$STATE/claude/projects" "$HOME/.claude/projects" \
  --bind "$STATE/opencode" "$HOME/.local/share/opencode" \
  --bind "$STATE/antigravity-cli" "$HOME/.gemini/antigravity-cli" \
  --chdir "$PROJECT" \
  --clearenv --setenv HOME "$HOME" --setenv PATH /usr/bin:/bin ... \
  -- <command>
```

`$STATE` is `<data dir>/state/<project>-<hash>`, the team's private session-state folder (see
[Harness session state](#harness-session-state)).

Use `--ro-bind-try` for optional paths that may not exist on the host (for example,
`/etc/ca-certificates` on some distros).

## Mounts

| Path | Mode | Why |
|---|---|---|
| `/usr`, `/bin`, `/lib`, `/lib64`, `/sbin` | read-only | toolchain and system |
| selected `/etc` files (resolver, TLS certs, passwd, group) | read-only | DNS, HTTPS, uid lookup |
| `$PROJECT` (the team's folder, including its `.team` folder and git worktrees) | read-write | the only writable project path |
| `<data dir>/state/<project>-<hash>/{claude/projects,opencode,antigravity-cli}` | read-write | harness session state for `--resume` (see below) |
| `<data dir>/sandbox-hub/` | read-only | the dedicated hub socket directory; connections work and a restarted hub can replace its socket |
| credential copies under the data dir | read-only | harness logins at the same path under the fake `$HOME` |
| `/tmp`, `$HOME` | `tmpfs` (empty) | scratch, throw-away fake home; the state folders are mounted into it |
| `/proc`, `/dev` | `--proc`, `--dev` | minimal |

Not mounted, ever: the real `$HOME`, `~/.ssh`, `~/.config`, `~/.claude`, `~/.local/share/opencode`,
`~/.gemini`, cloud CLI config, `.env*` files outside the project, the Docker socket. The rest of
the data directory — the team registry, the sandbox origin tokens, session-state parents, the hub
database and the logs — stays outside the sandbox; only the read-only session files (settings, MCP
config, plugin), the credential copies and the three per-team session-state folders are mounted.

The toolchain the team needs (Rust, node, git, gh, claude) must be found under the read-only paths. A
tool installed under `$HOME` is not visible; the team config may list extra read-only mounts, each
one an explicit decision.

## Team type and reconnect (host state)

Whether a team is *independent* — and so whether every launch goes through `bwrap` — is kept in a
host-side registry (`<data dir>/teams.toml`), keyed by the canonical project path. `team type`
writes it. The sandbox decision reads only that registry, never the project's
`.team/config.toml`: the project folder is writable by the sandbox, so an agent could otherwise
write `type = "default"` and escape on the next launch.

- The project config keeps a `type` key for display, but it is not authoritative. Nested project
  configs (a worktree's `.team/config.toml`, or one in any folder below the project root) are
  ignored for team type.
- The `bypassPermissions` mode that an independent team runs with comes from the host, not from a
  project file; it overrides any permission mode set in the project config. A default team keeps
  resolving the project config's permission modes exactly as before the sandbox, and the user
  config can still set one too.
- Migration: when the registry has no entry for a project, a host-side read adopts the project
  root's `[team] type` when it is `independent`. A default team is recorded when the host starts it
  (`jg-team-dev start`). From then on the registry is the only source.
- Reconnect/wake maps the session's `cwd` to the registered independent project that contains it.
  A session whose `cwd` resolves inside one always launches through `bwrap` in that project. The
  `cwd` is reported through the hub socket, but it only decides the sandbox: a session outside
  every registered independent project (a default team, an unregistered folder, or a missing
  folder) reconnects exactly as before the sandbox, unwrapped, without needing a registry entry.

### Session origin tokens

The team decision above is host-side, but register requests still travel from inside the sandbox. A
sandboxed process could therefore register a session with a `cwd` inside another project and ask
the host to reconnect it there. Lost register requests are closed off with a second listener and
the origin is bound at launch:

- The hub listens on a second socket, `<data dir>/sandbox-hub/hub.sock`, in addition to the host/default
  one. Its dedicated directory is mounted read-only at `/.jgt-team-dev-sandbox-hub/`, so socket
  replacements remain visible across hub restarts. `JGT_SOCKET` points to that mounted socket;
  the host/default socket is never mounted. Host clients and default teams keep their original socket.
- Every request on the sandbox socket must carry a valid launch token (`X-JGT-Sandbox-Token`).
  A request without one, or with an unknown, malformed or expired token, is rejected before it
  reaches any route. A register without a token in its body is rejected too, never stored as an
  untagged session, so every session registered through the sandbox socket is tagged.
- Every sandboxed launch gets a random 32-byte token (`JGT_SANDBOX_TOKEN`), generated on the host
  and passed only to that process in its environment. The host records the token's canonical
  project in `<data dir>/sandbox-tokens/` (folder 0700, one 0600 file per token, pruned after seven
  days). The folder is outside every sandbox mount, and the token never appears on a session.
- The harness's register call sends the token. The hub looks it up and tags the session with the
  recorded project. The `cwd` it reports is ignored for the decision: it is kept only when it
  really resolves inside the tagged project (a worker's worktree); otherwise the project replaces
  it. The tag is stored on the session (`sandbox_project`).
- On the original socket a request with no token stays an ordinary untagged session (the
  default-team flow, which needs no token); a request with an unknown, malformed or expired token
  is still rejected there.
- Reconnect and wake always wrap a tagged session in its tagged project, whatever `cwd` it reports
  and even if the host registry changed after the launch: a tagged session can never fall back to
  an unwrapped plan. Untagged sessions keep the `cwd`-based rule above. The token is redacted from
  the plan text shown in the app, CLI output and logs, and no hub list API returns it (the session
  carries only the project tag).
- A reset requested from inside the sandbox is authenticated with the same token. The hub rejects
  a request without a valid token or for a session it did not tag, decides the project from the
  token alone, and refuses a summary file that does not resolve inside that project. A worker start
  works the same way: the token names the project, the parent must be a Coordinator it tagged, and
  every path in the request must resolve inside the project.

## Lifecycle

The lifecycle hooks are the same for both team types: Claude Code's `SessionStart`, `Stop` and
`SessionEnd` hooks register the session with the hub, park the turn while waiting for messages,
and mark it disconnected when the process ends.

- **Default team:** `jg-team-dev start` runs `claude --bg`. The command returns at once and Claude
  Code's own daemon keeps the session; reconnect/wake uses `claude --bg --resume`.
- **Independent team:** there is no `--bg` handoff. `jg-team-dev start` runs the Coordinator in the
  foreground with `claude -p` **inside** `bwrap`. A background daemon cannot be used: it would live
  in bwrap's PID namespace and be killed when bwrap exits, or, if it reached a host daemon, run
  outside the sandbox. Instead bwrap stays the session's parent for its whole life. The `Stop` hook
  long-polls for the next message and blocks the end of the turn, so the process (and bwrap) stays
  alive while the Coordinator listens.
- The start command detaches that one `bwrap` process (its own process group), sends its output to
  `<data dir>/logs/coordinator-<project>-<hash>.log`, and returns once the `SessionStart` hook has
  registered the session with the hub. The hub's session view is the same as for a default team.
- When no message arrives within `timeouts.listen_secs`, the `Stop` hook marks the session
  disconnected and ends the turn; the foreground process exits and bwrap exits with it. The next
  message (or a usage-limit reset / stalled-card wake) starts a **new** bwrap with
  `claude -p --resume <session-id> <prompt>` and the same coordinator flags. Terminal reconnect
  resumes the same way; its terminal emulator stays on the host.
- A reset from inside the sandbox never starts its replacement there: `jg-team-dev reset` sends
  the launch token and the summary path to the hub, and the hub starts the fresh Coordinator in a
  new `bwrap` as its own child, in a new process group. The project comes from the token, not from
  the session's reported `cwd`; the replacement survives the old sandbox's exit and no second
  `bwrap` is nested. Outside a sandbox, `reset` starts the replacement itself exactly as before.
- A worker started from inside the sandbox is launched by the host. `jg-team-dev worker` prepares
  the worktree, run and brief inside the sandbox (where its git commands already run) and sends the
  launch token, role, task, brief path, project-relative folder and run, Board task and
  model/effort options to the hub. The hub takes the project from the token, refuses invalid
  tokens and paths outside the project, enforces the worker limits on the host (at most three
  workers at a time, one coder) and starts the same `worker-run` a host start would, with the
  host's data directory. That process wraps the worker in a new `bwrap` for the token's project
  with its own host-issued token (forced for that launch, even if the team registry changed since);
  the worker registers with that token (its harness through the sandbox socket). The host never
  runs the project's git worktree/snapshot steps; those stay inside the sandbox. Nothing is
  launched inside the requesting sandbox, so no `bwrap` is nested, and the CLI prints the hub's
  `Started …` line. Default-team host starts use a separate authenticated host request. The
  hub launches the installed runner beside the hub executable and retains its child handle.
  The host runner has a relay credential scoped to the worker and Coordinator. An executor's
  conversation and turn come from its active grant.
- The other commands a Coordinator uses from inside (`workers`, `sessions`, `run start/finish`,
  git-policy) do not touch the data directory: the first two use the hub, `run` the project's
  `.team` folder and git-policy the config and git, so they keep working inside the sandbox
  unchanged. For an independent team, git-policy (and the hub's Board routing) treats every git
  step as ON, whatever the user's `[git]` switches say; the branch pattern is kept.
- There is no unwrapped fallback: if `bwrap` is missing, unprivileged namespaces do not work, or
  the sandbox spec cannot be built, the launch fails and the Coordinator does not start.

### Inspecting worker dispatches

Use `jg-team-dev workers dispatch WORKER [--generation GENERATION]` from an authenticated
host Coordinator or its active host executor. Use the full external worker ID printed at
dispatch. Omit the generation for the latest attempt in this project. Each continuation has
a new generation, even when the worker ID and conversation are reused. The host-only
`GET /v1/workers/dispatch?worker=WORKER&generation=GENERATION` also accepts the existing
terminal operator attachment from the exact attached process. A sandbox or an unattached
shell cannot perform this inspection. Never copy credentials to run the command.

The hub records the reservation and origin before spawn. Its private connection to the
runner records startup phases and the child wait status. The hub waits separately for
the runner. Status numbers are raw Unix wait statuses. A wrapped process is the sandbox
launcher, so a successful spawn alone cannot establish that the model ran. Board event IDs
and run file line numbers show missing, duplicate or late announcements. The run file is
writable and cannot establish execution or termination. Inspection never changes a
reservation, review, task or run.

A pre-start failure describes the observed attempt only. Completion describes the observed
processes only. Neither authorizes a retry, review decision, Git operation or reconciliation.
A missing PID or session, elapsed timeout, empty worker list, unmatched start or reported
termination cannot establish a safe stop. Treat PID reuse, interrupted supervision, possible
descendants, unresolved grants and possible Git or provider effects as blockers. Legacy
lookup uses project-scoped session and origin records and a fallback search of up to 256
recent Board events. A missing match leaves the history unknown. No process observations
are backfilled.

## Harness session state

A session transcript cannot live only in the fake tmpfs `$HOME`: `--resume` would not find it
after the next process, and the hub would see a transcript path that does not exist on the host.
Each team therefore gets a private state folder, created on every launch:

```
<data dir>/state/<project>-<hash>/
  claude/projects       -> $HOME/.claude/projects
  opencode              -> $HOME/.local/share/opencode
  antigravity-cli       -> $HOME/.gemini/antigravity-cli
```

- The folder (and each leaf) is created with mode 0700, outside the project. Only these leaves are
  mounted read-write, not their parents, so the sandbox cannot replace a mount root or turn a
  parent into a symlink to the real home.
- What each holds: Claude Code's `projects/<encoded-cwd>/<session>.jsonl` transcripts (what
  `--resume` reads), OpenCode's session databases (`opencode.db` and per-session files), and
  Antigravity's conversation store and summary database.
- Credentials are **not** kept here. The model-login copies still live under
  `<data dir>/credentials/...` and are mounted read-only over the state folder where their path
  overlaps (`auth.json`, the Antigravity token). A harness write to a credential file still fails,
  as before.
- The hub does not end a sandboxed session when the fake-home transcript path is missing on the
  host: the transcript is in the state folder, outside the sandbox's fake `$HOME`, and the hub has
  no reason to treat it as deleted.
- **Risk:** these transcripts persist outside the sandbox. They contain the conversation, command
  output and anything the agent read in the project, and any process of the user (or the sandbox,
  while it runs) can read or write that folder. It is user data like the hub database, not a
  security boundary; delete `<data dir>/state/` to forget the sessions. The sandbox can also fill
  its own state folder, which is the one part of the data directory it can write.

## Environment

`--clearenv`, then pass an allowlist only: `HOME` (the fake one), `PATH`, `LANG`, `TERM`, the hub
variables (session id, and `JGT_SOCKET` pointing at the sandbox listener), and the per-launch
origin token (`JGT_SANDBOX_TOKEN`). Nothing else is inherited. The token value appears in the
`bwrap` arguments on the host but is redacted from displayed plans; no secret value appears in
logs, briefs or chat.

## Credentials

- **Model logins:** at each session start, the credential files the known harnesses keep in the
  user's home are copied, when present, into a per-team folder under jg-team-dev's data directory
  (`<data dir>/credentials/<project>-<hash>/`, outside the project and outside the harness config
  directories):

  | Harness | File under the real `$HOME` |
  |---|---|
  | Claude Code | `.claude/.credentials.json` |
  | OpenCode | `.local/share/opencode/auth.json` |
  | Antigravity | `.gemini/antigravity-cli/antigravity-oauth-token` |

  The folder is created with mode 0700 and each copy is written with mode 0600. The copies are
  refreshed from the real files every time a session starts, so a login refreshed outside the
  sandbox is picked up on the next run. Missing files are skipped; the harness then reports that it
  is not logged in.
- The copies are mounted read-only into the fake `$HOME` at the same relative path (for example
  `$HOME/.claude/.credentials.json`). The real `~/.claude`, `~/.local/share/opencode` and `~/.gemini`
  directories are never mounted.
- **Risk:** the sandbox can read these copies, so an agent with network access can exfiltrate the
  model login. The sandbox limits which files an agent can touch, not what it can send out; use a
  dedicated login for the team where that matters.
- A token the harness refreshes inside the sandbox stays inside the tmpfs `$HOME` and does not reach
  the host. Writing the read-only mounted copy itself fails, so a refresh that replaces that file
  must happen outside the sandbox; otherwise the next session starts from the host copy again.
- **Git and provider CLI:** each independent `git-coder` uses the host's existing `gh` or `glab`
  login for the registered repository. JG Team obtains the current credential from the provider
  CLI and keeps a private copy for the worker's read-only mount. Missing authentication blocks the
  worker; log in on the host with `gh auth login` or `glab auth login`. The worker can read and
  exfiltrate this credential and receives all permissions granted to that login, which can extend
  beyond the registered repository. The provider enforces its actual scope.
- A Git worker currently requires a single registered GitHub.com or GitLab.com repository with
  an unchanged `origin`. Other workers do not receive this token. Missing model credentials are
  still skipped; the corresponding harness reports that it is not logged in.

## Network

`--share-net`: the sandbox needs the model API, GitHub and package registries. `bwrap` cannot filter
by host, so this is all or nothing. The Git worker can exfiltrate its host CLI credential;
the mounted model-login copies are also readable and can be sent out
(see [Credentials](#credentials)). A host allowlist (a local proxy) is a possible later step and out
of scope.

## Resource limits

None from `bwrap`. Optional, outside this design: wrap the whole command in
`systemd-run --user -p MemoryMax=... -p CPUQuota=...`.

## Dependency check

`bubblewrap` is the only new dependency. Creating or switching a team to independent mode checks that
`bwrap` is on `PATH` and that it can create an unprivileged user namespace while disabling and
asserting that descendants cannot create user namespaces (`bwrap --unshare-all --unshare-user
--disable-userns --assert-userns-disabled --ro-bind / / true`). `--disable-userns` requires the
explicit `--unshare-user`. Every sandbox launch uses these restrictions, so older bubblewrap builds
that do not support them fail closed instead of running a weaker sandbox. This requirement applies
to independent sandbox launches; ordinary unsandboxed launches are unchanged. When the check fails,
the install hint is `pacman -S bubblewrap` or `apt install bubblewrap`.

## Threat model

Protects against: an agent reading or changing anything outside the project, reading the user's real
home or the real credential files, leaving processes behind, writing to the system, and changing
the decision that it should be sandboxed.

What the sandbox can write: the project folder (including `.team/config.toml`, `.team/agents.json`,
`.team/worktrees/` and anything else in the project), its own session-state folder under the data
directory, its tmpfs `$HOME` and `/tmp`. What it cannot write: the rest of the data directory (the
team registry, the sandbox-token folder, the credential copies, other teams' state, the hub
database and logs), the user's real home, and the system paths, which are read-only or absent. The
sandbox hub socket is reachable but not writable as a file; the host/default socket is not
reachable at all.

Because the project config is writable, it is never trusted for the sandbox decision. The
independent/default type comes from the host registry, a nested project config cannot set the team
type, and an independent team's `bypassPermissions` comes from the host over any project value.
Reconnect wraps a session only when its `cwd` resolves inside a registered independent project, or
when its launch token tagged it as sandboxed; the latter always wraps it in its origin project and
never trusts the reported `cwd` or a later registry change. A reset from inside a sandbox starts
nothing itself: the token-authenticated hub endpoint takes the project from the token and refuses
a summary outside it. A worker start from inside a sandbox also starts nothing there: the hub takes
the project from the token, checks the parent and every path against it, enforces the limits on the
host and starts the same `worker-run` the host start uses, whose worker wraps itself with a
host-issued token. Because the sandbox can swap any path in its project for a symlink at any time
(even after the hub checked it), the host never follows a symlink there for such a worker: the hub
reads the brief itself, component by component with `O_NOFOLLOW`, regular single-link file only,
at most 1 MiB, and hands `worker-run` a 0600 copy in the data directory; `worker-run` writes the
worker result, the resume brief and the `events.jsonl` lines the same way, beneath the project's
directory descriptor, and refuses a symlink, FIFO or hard link instead of writing through it. The
sandbox only reaches the second hub socket, where every request needs a
valid launch token and a register without one is rejected; a sandboxed process therefore cannot
create an untagged session or choose a foreign `cwd` for one. Only the host/default socket, which
is not mounted into the sandbox, still accepts untagged sessions; such a session whose folder lies
outside every registered independent project resumes exactly as before, unwrapped (the default
team flow). The origin tokens are random per launch, stored 0600 in a 0700 folder under the data
directory that is not mounted into the sandbox, and returned by no hub API; a register with an
unknown token is rejected rather than treated as untagged. One migration gap remains: if a project
was independent before this version and its config is tampered with *before* the first host-side
launch under this version, that first launch can read the wrong type; after the registry entry
exists, later edits cannot change it, and the first reconnect issues a token that pins the session
from then on.

Does not protect against: network exfiltration of what is inside the project or of the mounted
credential copies (see [Credentials](#credentials)), abuse of the host CLI credential
(once it exists), kernel or `bwrap` vulnerabilities, a malicious change inside the project itself
(that is the job of the reviewer and the pipeline gate).

## Manual check

```
set -eu
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
project="$tmp/project"
home="$tmp/home"
write_probe="/usr/.team-sandbox-write-test-${tmp##*/}"
mkdir -p "$project" "$home"
touch "$project/marker"

bwrap --unshare-all --share-net --die-with-parent \
  --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --ro-bind-try /lib64 /lib64 \
  --proc /proc --dev /dev --tmpfs /tmp --tmpfs "$home" \
  --bind "$project" "$project" --chdir "$project" \
  --clearenv --setenv HOME "$home" --setenv PATH /usr/bin:/bin \
  --setenv WRITE_PROBE "$write_probe" \
  -- sh -c '
    set -eu
    ls -l
    if [ -e "$HOME/.ssh" ]; then
      echo "unexpected: ~/.ssh is visible" >&2
      exit 1
    fi
    echo "~/.ssh is absent"
    if [ -e "$WRITE_PROBE" ]; then
      echo "write-test path already exists" >&2
      exit 1
    fi
    if touch "$WRITE_PROBE" 2>/dev/null; then
      rm -f "$WRITE_PROBE"
      echo "/usr is writable" >&2
      exit 1
    fi
    echo "/usr is read-only"
  '
```

This uses only temporary project and home directories. It must list the project, confirm that
`~/.ssh` is absent, and fail to write under `/usr`.

## Acceptance check

Manual, on a machine with `bwrap` and a harness login. Use a scratch project, not a real one.

```sh
set -eu
project=/tmp/jgt-sandbox-acceptance
rm -rf "$project"
mkdir -p "$project/.team"
git -C "$project" init -q
printf '[team]\ntype = "independent"\n' > "$project/.team/config.toml"

# A marker in the real home must not be visible inside the sandbox.
real_home="$HOME"
probe="$real_home/.jgt-sandbox-home-probe"
: > "$probe"
cd "$project"
jg-team-dev sandbox --project "$project" -- sh -c '
  set -eu
  test ! -e "$HOME/.ssh"
  test ! -e "$HOME/.jgt-sandbox-home-probe"
  echo "real home and ~/.ssh are hidden"
'
rm -f "$probe"
```

The end-to-end run (the Coordinator and every worker must go through `bwrap`, with no permission
denial):

```sh
cd /tmp/jgt-sandbox-acceptance
jg-team-dev start
jg-team-dev task create --queue --title "Sandbox acceptance" \
  "Create a file named sandbox-ok in the project, then finish."
```

Wait in the app until the task reaches Done; `test -f /tmp/jgt-sandbox-acceptance/sandbox-ok`
confirms the worker ran inside the project. The two `test ! -e` checks above confirm the real
`$HOME` (including `~/.ssh`) is not visible; only the fake tmpfs home, the credential copies and
the team's session-state folders are.

For this team the Coordinator runs in the foreground inside `bwrap` (`claude -p`, no `--bg`). Its
process appears on the host as `bwrap`, not as a Claude Code daemon. After it sleeps (no message for
`timeouts.listen_secs`), send it a message: the new process resumes with `--resume` and the same
conversation. The transcripts are under `<data dir>/state/<project>-<hash>/claude/projects/`.

## Follow-up tasks

JGT-117 (the command that builds the line), JGT-118 (run the Coordinator and workers inside it),
JGT-121 (git steps always allowed), JGT-124 (team type switch).

Model logins are the user's copied credential files, not a separate team login.
# Worker questions

Independent-team workers can call `worker_ask` with a task question and wait up to an hour
(15 minutes by default). The hub sends it only to the worker's current coordinator and records
the question and answer in the task activity. The coordinator answers with `worker_answer`;
the worker continues with that answer, or reports a blocker on timeout. Only the bound worker
can wait for its answer, and only its current coordinator can answer it. Decisions about scope,
security, spending, or irreversible actions still require the coordinator to ask the user.
