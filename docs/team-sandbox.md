# Team sandbox (independent mode)

Design for running a team's Coordinator and workers with `--allow-everything` inside one small
[bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`) sandbox per team. The sandbox makes
"allow everything" acceptable: the blast radius is the project folder, not the user's home.

## Goals and non-goals

- Goal: a team of type *independent* runs without permission prompts, safely.
- Goal: as little code as possible. The sandbox is one function that builds a `bwrap` command line.
- Non-goal: our own namespace, mount or `pivot_root` code, scratch worlds, sandbox-state directories
  or teardown logic. Everything lives only as long as the process (`--die-with-parent`).
- Non-goal: container images or a daemon (no Podman or Docker).

## Command line

```
bwrap \
  --unshare-all --share-net --die-with-parent \
  --ro-bind /usr /usr \
  --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib /lib64 --symlink usr/sbin /sbin \
  --ro-bind /etc/resolv.conf /etc/resolv.conf \
  --ro-bind /etc/ssl /etc/ssl \
  --ro-bind-try /etc/ca-certificates /etc/ca-certificates \
  --ro-bind /etc/passwd /etc/passwd --ro-bind /etc/group /etc/group \
  --proc /proc --dev /dev --tmpfs /tmp --tmpfs "$HOME" \
  --bind "$PROJECT" "$PROJECT" \
  --bind "$PROJECT/.team" "$PROJECT/.team" \
  --chdir "$PROJECT" \
  --clearenv --setenv HOME "$HOME" --setenv PATH /usr/bin:/bin ... \
  -- <command>
```

Use `--ro-bind-try` for optional paths that may not exist on the host (for example,
`/etc/ca-certificates` on some distros).

## Mounts

| Path | Mode | Why |
|---|---|---|
| `/usr`, `/bin`, `/lib`, `/lib64`, `/sbin` | read-only | toolchain and system |
| selected `/etc` files (resolver, TLS certs, passwd, group) | read-only | DNS, HTTPS, uid lookup |
| `$PROJECT` (the team's folder, including its git worktrees) | read-write | the only writable host path |
| `$PROJECT/.team` | read-write | hub state, briefs, runs, worktrees |
| hub socket | read-write | the Coordinator and workers reach the hub (see below) |
| `/tmp`, `$HOME` | `tmpfs` (empty) | scratch, throw-away fake home |
| `/proc`, `/dev` | `--proc`, `--dev` | minimal |

Not mounted, ever: the real `$HOME`, `~/.ssh`, `~/.config`, `~/.claude/.credentials.json`, cloud CLI
config, `.env*` files outside the project, the Docker socket.

The toolchain the team needs (Rust, node, git, gh, claude) must be found under the read-only paths. A
tool installed under `$HOME` is not visible; the team config may list extra read-only mounts, each
one an explicit decision.

## Environment

`--clearenv`, then pass an allowlist only: `HOME` (the fake one), `PATH`, `LANG`, `TERM`, the hub
variables (session id, socket path) and the scoped token variable below. Nothing else is inherited. No
secret value appears in the command line, logs, briefs or chat.

## Credentials

- **git and gh:** one scoped token, limited to the team's repository (a fine-grained GitHub token
  with contents and pull-request access, or a deploy key). It is stored in a file readable by the user
  only, outside the project, and handed to the sandbox as a read-only file or an environment variable
  from the allowlist. It is never the user's own login.
- **Model login:** provided the same way, explicitly, per team. The Claude credentials file of the
  user is not mounted.
- If the token is missing, team creation in independent mode asks the user how to provide it; the
  Coordinator never goes looking for secrets.

## Network

`--share-net`: the sandbox needs the model API, GitHub and package registries. `bwrap` cannot filter
by host, so this is all or nothing. With `--allow-everything` the scoped token is the main safeguard:
what an agent could exfiltrate is limited to one repository. A host allowlist (a local proxy) is a
possible later step and out of scope.

## Resource limits

None from `bwrap`. Optional, outside this design: wrap the whole command in
`systemd-run --user -p MemoryMax=... -p CPUQuota=...`.

## Dependency check

`bubblewrap` is the only new dependency. Creating or switching a team to independent mode checks that
`bwrap` is on `PATH` and that unprivileged user namespaces work (`bwrap --unshare-all --ro-bind / /
true`), and shows the install hint (`pacman -S bubblewrap`, `apt install bubblewrap`) when not.

## Threat model

Protects against: an agent reading or changing anything outside the project, reading the user's
credentials, leaving processes behind, writing to the system.

Does not protect against: abuse of the scoped token within its repository, network exfiltration of
what is inside the project, kernel or `bwrap` vulnerabilities, a malicious change inside the project
itself (that is the job of the reviewer and the pipeline gate).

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
  --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib /lib64 \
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

## Follow-up tasks

JGT-117 (the command that builds the line), JGT-118 (run the Coordinator and workers inside it),
JGT-121 (git steps always allowed), JGT-124 (team type switch).
