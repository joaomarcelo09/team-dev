import contextlib
import fcntl
import hashlib
import json
import os
import pwd
import re
import resource
import signal
import stat
import struct
import subprocess
import sys
import tempfile
import urllib.parse

GIT = "/usr/bin/git"
ENV = {"PATH": "/usr/bin:/bin", "HOME": "/nonexistent", "GIT_CONFIG_NOSYSTEM": "1",
       "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_ATTR_NOSYSTEM": "1",
       "GIT_NO_REPLACE_OBJECTS": "1", "GIT_OPTIONAL_LOCKS": "0", "GIT_ALLOW_PROTOCOL": ""}
MIB = 1024 * 1024


def require(condition):
    if not condition:
        raise ValueError("inspection refused")


def records(data):
    for line in data.decode().removesuffix("\n").split("\n"):
        require(all(ch.isprintable() or ch == "\t" for ch in line))
        yield line


def oid(value):
    require(re.fullmatch("[0-9a-f]{40}", value) and value != "0" * 40)
    return value


def branch(name):
    require(re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_./-]{0,200}", name))
    require(".." not in name and not name.endswith("."))
    for part in name.split("/"):
        require(part and not part.startswith(".") and not part.endswith(".lock"))
    return name


def github(endpoint):
    env = {"PATH": "/usr/bin:/bin", "HOME": pwd.getpwuid(os.getuid()).pw_dir,
           "GH_PROMPT_DISABLED": "1", "GH_NO_UPDATE_NOTIFIER": "1", "GH_NO_EXTENSION_UPDATE_NOTIFIER": "1"}
    with tempfile.TemporaryFile(dir="/tmp") as output:
        subprocess.run(["/usr/bin/gh", "api", "--hostname", "github.com", "--method", "GET", endpoint],
                       cwd="/", env=env, stdin=subprocess.DEVNULL, stdout=output,
                       stderr=subprocess.DEVNULL, timeout=6, check=True)
        require(output.tell() <= MIB)
        output.seek(0)
        return json.load(output)


def provider(request, get):
    repo = request["repository"]
    require(re.fullmatch(r"[A-Za-z0-9_-]+/[A-Za-z0-9_.-]+", repo))
    require(repo.split("/")[1] not in (".", ".."))
    root = "repos/" + repo
    api = "https://api.github.com/" + root
    identity = get(root)
    number = identity["id"]
    require(type(number) is int and number > 0 and request["provider"] == "github.com")

    def same_repo(item):
        require(type(item["id"]) is int and item["id"] == number and item["full_name"] == repo and item["url"] == api)

    same_repo(identity)
    default = branch(identity["default_branch"])

    def live(name, task=False):
        branch(name)
        result = get(root + "/branches/" + urllib.parse.quote(name, safe=""))
        require(result["name"] == name)
        if task:
            require(name.lower() not in (default.lower(), "main", "master", "develop", "trunk", "production"))
            require(result["protected"] is False)
        head = oid(result["commit"]["sha"])
        require(result["commit"]["url"] == api + "/commits/" + head)
        return head

    base = live(default)
    target = request["target"]["boundaries"][-1]
    merged = live(target["branch"], True)
    pr_id = None
    merged_at = None
    if request["sibling"]:
        source = request["sibling"]["boundaries"][-1]
        require(source["branch"] != target["branch"])
        require(live(source["branch"], True) == source["commit_id"])
        pr = request["merged_sibling_pr"]
        require(type(pr) is int and pr > 0)
        pull = get(root + "/pulls/" + str(pr))
        require(type(pull["number"]) is int and pull["number"] == pr and pull["url"] == api + "/pulls/" + str(pr))
        pr_id = pull["id"]
        merged_at = pull["merged_at"]
        require(type(pr_id) is int and pr_id > 0)
        require(pull["state"] == "closed" and pull["merged"] is True)
        require(isinstance(merged_at, str) and re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ", merged_at))
        require(pull["merge_commit_sha"] == merged)
        for side, boundary in [("base", target), ("head", source)]:
            same_repo(pull[side]["repo"])
            require(pull[side]["ref"] == boundary["branch"])
            require(pull[side]["sha"] == boundary["commit_id"])
    else:
        require(request["merged_sibling_pr"] is None)
    return number, default, base, merged, pr_id, merged_at


def mount_id(fd):
    with open(f"/proc/self/fdinfo/{fd}", encoding="ascii") as file:
        for line in file:
            if line.startswith("mnt_id:"):
                return int(line.split()[1])
    raise ValueError("missing mount identity")


class Workspace:
    def __init__(self, path):
        require(path.startswith("/") and os.path.realpath(path) == path and path != "/")
        self.path = path
        self.root = os.open("/", os.O_RDONLY | os.O_DIRECTORY)
        self.mount = None
        with self.open(path[1:], True) as root:
            os.close(self.root)
            self.root = os.dup(root)
            self.mount = mount_id(root)

    @contextlib.contextmanager
    def open(self, name, directory=False):
        flags = os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW
        fd = os.dup(self.root)
        try:
            parts = name.split("/") if name else []
            for i, part in enumerate(parts):
                require(part not in ("", ".", ".."))
                folder = i < len(parts) - 1 or directory
                prior = os.stat(part, dir_fd=fd, follow_symlinks=False)
                require(stat.S_ISDIR(prior.st_mode) if folder else stat.S_ISREG(prior.st_mode))
                child = os.open(part, flags | (os.O_DIRECTORY if folder else 0), dir_fd=fd)
                os.close(fd)
                fd = child
                info = os.fstat(fd)
                require(os.path.samestat(prior, info))
                require(self.mount is None or mount_id(fd) == self.mount)
                require(folder or (stat.S_ISREG(info.st_mode) and info.st_nlink == 1))
            yield fd
        finally:
            os.close(fd)

    def names(self, path):
        with self.open(path, True) as fd:
            names = sorted(os.listdir(fd))
            require(len(names) <= 50000)
            return names

    def read(self, path, limit=MIB, expected=None):
        with self.open(path) as fd:
            before = os.fstat(fd)
            require(expected is None or identity(before) == expected)
            require(before.st_size <= limit)
            with os.fdopen(os.dup(fd), "rb") as file:
                data = file.read(limit + 1)
            after = os.fstat(fd)
            require(len(data) == before.st_size == after.st_size)
            require(before.st_ctime_ns == after.st_ctime_ns and before.st_mode == after.st_mode)
            return data

    def line(self, path):
        value, = records(self.read(path, 4096))
        require(value.isprintable() and value.strip() == value)
        return value

    def files(self, path):
        with self.open(path, True) as fd:
            for name in sorted(os.listdir(fd)):
                info = os.stat(name, dir_fd=fd, follow_symlinks=False)
                full = path + "/" + name
                if stat.S_ISDIR(info.st_mode):
                    yield from self.files(full)
                else:
                    require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1)
                    yield full, info


def config(ws, repo):
    raw = ws.read(".git/config")
    section = None
    urls = []
    for line in records(raw):
        line = line.strip()
        if not line or line.startswith(("#", ";")):
            continue
        require("\\" not in line)
        if line.startswith("["):
            require(re.fullmatch(r'\[(core|user|remote "origin"|branch "[a-zA-Z0-9_./-]+")\]', line))
            section = line.split()[0].strip("[]")
            continue
        key, value = [part.strip() for part in line.split("=", 1)]
        key = key.lower()
        if section == "core":
            require((key, value) in {("repositoryformatversion", "0"), ("filemode", "true"),
                                     ("bare", "false"), ("logallrefupdates", "true"),
                                     ("ignorecase", "false"), ("autocrlf", "false")})
        elif section == "remote" and key == "url":
            urls.append(value)
        elif section == "remote":
            require(key == "fetch" and value == "+refs/heads/*:refs/remotes/origin/*")
        elif section == "branch":
            require(key in ("remote", "merge", "vscode-merge-base"))
        else:
            require(section == "user" and key in ("name", "email"))
    require(len(urls) == 1)
    require(urls[0] in [prefix + repo + suffix for prefix in
                        ("https://github.com/", "git@github.com:", "ssh://git@github.com/")
                        for suffix in ("", ".git")])
    effective = subprocess.check_output(
        [GIT, "config", "--no-includes", "--file", "-", "--null", "--get-all", "remote.origin.url"],
        input=raw, env=ENV, cwd="/", stderr=subprocess.DEVNULL, timeout=2)
    require(effective == urls[0].encode() + b"\0")
    return raw


def packed_references(data):
    require(data.endswith(b"\n"))
    refs = {}
    previous = ""
    can_peel = False
    for number, line in enumerate(records(data)):
        if number == 0 and line.startswith("#"):
            require(re.fullmatch(r"# pack-refs with: peeled(?: fully-peeled)? sorted ?", line))
            continue
        if line.startswith("^"):
            require(can_peel)
            oid(line[1:])
            can_peel = False
            continue
        value, name = line.split(" ")
        require(name.startswith("refs/") and not name.startswith("refs/replace/"))
        branch(name[5:])
        require(previous < name)
        refs[name] = oid(value)
        previous = name
        can_peel = name.startswith("refs/tags/")
    return refs


def references(ws):
    refs = {}
    if "packed-refs" in ws.names(".git"):
        refs = packed_references(ws.read(".git/packed-refs", 4 * MIB))
    require("replace" not in ws.names(".git/refs"))
    for path, _ in ws.files(".git/refs"):
        require(not path.endswith(".lock"))
        name = path[5:]
        branch(name[5:])
        value = ws.line(path)
        if name.startswith("refs/jgt/"):
            require(name not in refs or refs[name] == value)
        if value.startswith("ref: "):
            require(name == "refs/remotes/origin/HEAD")
        else:
            oid(value)
        refs[name] = value
    return refs


def identity(info):
    return info.st_dev, info.st_ino, info.st_mode, info.st_size, info.st_ctime_ns


def object_state(ws):
    root = ".git/objects"
    result = {}
    folders = ws.names(root)
    require({"info", "pack"} <= set(folders))
    for name in folders:
        require(name in ("info", "pack") or re.fullmatch("[0-9a-f]{2}", name))
    for path in [root] + [root + "/" + name for name in folders]:
        with ws.open(path, True) as fd:
            result[path] = identity(os.fstat(fd))
    require(not set(ws.names(root + "/info")) - {"packs", "commit-graph", "commit-graphs"})
    for path, info in ws.files(root):
        require(len(result) < 100000)
        result[path] = identity(info)
    return result


def copy_objects(ws, dest, manifest):
    total = 0
    objects = ".git/objects"
    require(not set(ws.names(objects + "/info")) - {"packs", "commit-graph", "commit-graphs"})
    for path, info in ws.files(objects):
        rel = path[len(objects) + 1:]
        if rel.startswith("info/"):
            continue
        if re.fullmatch(r"pack/pack-[0-9a-f]{40}\.(idx|rev|bitmap)", rel):
            continue
        require(re.fullmatch(r"pack/pack-[0-9a-f]{40}\.pack|[0-9a-f]{2}/[0-9a-f]{38}", rel))
        total += info.st_size
        require(total <= 384 * MIB)
        target = dest + "/objects/" + rel
        os.makedirs(os.path.dirname(target), exist_ok=True)
        with open(target, "xb") as file:
            file.write(ws.read(path, info.st_size, manifest[path]))
        if rel.endswith(".pack"):
            subprocess.run([GIT, "--git-dir=" + dest, "index-pack", target],
                           env=ENV, cwd=dest, check=True, timeout=10, stdin=subprocess.DEVNULL,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            source_index = path[:-5] + ".idx"
            with open(target[:-5] + ".idx", "rb") as index:
                require(index.read(16 * MIB + 1) == ws.read(source_index, 16 * MIB, manifest[source_index]))


class Objects:
    def __init__(self, process):
        self.process = process
        self.total = 0
        self.commits = {}

    def read(self, value, kind):
        query = oid(value).encode()
        self.process.stdin.write(query + b"\n")
        self.process.stdin.flush()
        stream = self.process.stdout
        name, actual, size = stream.readline(128).split()
        require(name == query and actual == kind.encode())
        length = int(size)
        self.total += length
        require(length <= 8 * MIB and self.total <= 256 * MIB)
        data = stream.read(length)
        require(len(data) == length and stream.read(1) == b"\n")
        require(hashlib.sha1(actual + b" " + size + b"\0" + data).hexdigest() == value)
        return data

    def commit(self, value):
        if value not in self.commits:
            require(len(self.commits) < 8192)
            headers, _ = self.read(value, "commit").split(b"\n\n", 1)
            lines = list(records(headers))
            require(lines[0].startswith("tree "))
            tree = oid(lines[0][5:])
            parents = []
            for number, line in enumerate(lines[1:], 1):
                require(not line.startswith("tree "))
                if line.startswith("parent "):
                    require(number == len(parents) + 1)
                    parents.append(oid(line[7:]))
            self.commits[value] = dict(commit=value, tree=tree, parents=parents)
        return self.commits[value]

    def ancestor(self, base, head, stop=None):
        seen = set()
        pending = [head]
        while pending:
            current = pending.pop()
            if current == base:
                return True
            if current not in seen and current != stop:
                seen.add(current)
                pending.extend(self.commit(current)["parents"])
        return False

    def tree(self, value, prefix=""):
        data = self.read(value, "tree")
        entries = {}
        offset = 0
        previous = b""
        names = set()
        while offset < len(data):
            end = data.index(b"\0", offset)
            mode, name = data[offset:end].split(b" ", 1)
            key = name + (b"/" if mode == b"40000" else b"")
            require(previous < key and b"/" not in name)
            require(name not in names)
            names.add(name)
            previous = key
            path = prefix + name.decode()
            safe_name(name.decode(), prefix)
            child = oid(data[end + 1:end + 21].hex())
            offset = end + 21
            if mode == b"40000":
                subtree = self.tree(child, path + "/")
                require(subtree)
                entries.update(subtree)
            else:
                require(mode in (b"100644", b"100755"))
                if name == b".gitattributes":
                    attributes = self.read(child, "blob")
                    require(not re.search(rb"(filter|working-tree-encoding|ident|export-subst|textconv)", attributes))
                entries[path] = (mode.decode(), child)
            require(len(entries) <= 30000)
        return entries


def safe_name(name, prefix=""):
    lower = name.casefold()
    require(name and name.isprintable() and "\\" not in name)
    sensitive = {".ssh", ".aws", ".azure", ".gcloud", "gcloud", ".kube", ".docker", ".oci",
                 ".npmrc", ".pypirc", ".env", ".netrc", "_netrc", ".git-credentials", ".pgpass",
                 "application_default_credentials.json", "kubeconfig", "auth.json", ".gnupg",
                 ".helm", "repositories.yaml", "repositories.yml", ".dockercfg",
                 "jwk.json", "jwks.json"}
    path = "/" + prefix.casefold() + lower
    if (lower in sensitive or path.endswith(("/registry/config.json", "/docker/config.json"))
            or lower.startswith(("id_", "credentials", "service-account", "client_secret"))
            or lower.endswith((".pem", ".key", ".p12", ".pfx", ".ppk", ".jks", ".keystore", ".jwk", ".jwks"))
            or lower.startswith(".env.") and lower not in (".env.example", ".env.sample", ".env.template")):
        raise IncompleteMaterial()
    require(lower not in (".", "..", ".git", ".team"))


def plan_epoch(objects, remaining, root, epoch, number):
    previous = None
    while True:
        epoch += 1
        prefix = root + f"epochs/{epoch:06}/"
        base = oid(remaining.pop(prefix + "base"))
        start = objects.commit(base)["tree"]
        if previous:
            require(base != previous and objects.ancestor(previous, base))
        first = prefix + f"rounds/{number:06}-{number:06}/"
        if first + "end" in remaining:
            return epoch, prefix, base, start
        require(number == 1 and remaining.pop(first + "start") == start)
        previous = base


def history(objects, refs, task):
    root = "refs/jgt/" + task["key"].lower() + "/commit-plan/"
    remaining = {key: value for key, value in refs.items() if key.startswith(root)}
    plans = []
    epoch = 0
    prefix = None
    for number, boundary in enumerate(task["boundaries"], 1):
        require(boundary["round"] == number)
        if prefix is None or prefix + f"commits/{number:06}" not in remaining:
            epoch, prefix, base, start = plan_epoch(objects, remaining, root, epoch, number)
            if plans:
                require(base == plans[-1]["commits"][-1]["commit"])
            plan = dict(epoch=epoch, base_commit=base, rounds=[])
            plans.append(dict(plan=plan, base_tree=start, commits=[]))
        label = prefix + f"rounds/{number:06}-{number:06}/"
        require(remaining.pop(label + "start") == start)
        end = oid(remaining.pop(label + "end"))
        receipt = oid(remaining.pop(prefix + f"commits/{number:06}"))
        require(receipt == boundary["commit_id"])
        commit = objects.commit(receipt)
        require(commit["parents"] == [base] and commit["tree"] == end and end != start)
        plan["rounds"].append(dict(number=number, source_round=number, start_tree=start, tree=end, merge_parent=None))
        plans[-1]["commits"].append(commit)
        base, start = receipt, end
    require(not remaining and plans[-1]["commits"][-1]["tree"] == task["tree"])
    require(plans[0]["base_tree"] != task["tree"])
    return plans


def index_entries(data):
    require(hashlib.sha1(data[:-20]).digest() == data[-20:])
    signature, version, count = struct.unpack(">4sII", data[:12])
    require(signature == b"DIRC" and version == 2 and count <= 30000)
    offset = 12
    entries = {}
    previous = b""
    for _ in range(count):
        mode, blob, flags = struct.unpack(">I12x20sH", data[offset + 24:offset + 62])
        end = data.index(b"\0", offset + 62)
        name = data[offset + 62:end]
        require(flags == len(name) and flags < 4095 and name > previous)
        previous = name
        entries[name.decode()] = (format(mode, "o"), blob.hex())
        offset += (end - offset + 8) // 8 * 8
        require(not any(data[end:offset]))
    while offset < len(data) - 20:
        extension, length = struct.unpack(">4sI", data[offset:offset + 8])
        require(extension == b"TREE")
        offset += 8 + length
    require(offset == len(data) - 20)
    return entries


def registrations(ws):
    locations = {}
    heads = {ws.line(".git/HEAD")}
    prefix = ws.path + "/.team/worktrees/"
    worktrees = set(ws.names(".team/worktrees"))
    for entry in ws.names(".git/worktrees"):
        admin = ".git/worktrees/" + entry
        location = ws.line(admin + "/gitdir")
        require(location.startswith(prefix) and location.endswith("/.git"))
        name = location[len(prefix):-5]
        require(name and "/" not in name and name not in locations)
        require(name in worktrees)
        directory = ".team/worktrees/" + name
        require(ws.line(directory + "/.git") == "gitdir: " + ws.path + "/" + admin)
        require(ws.line(admin + "/commondir") == "../..")
        head = ws.line(admin + "/HEAD")
        if head.startswith("ref: refs/heads/"):
            require(head not in heads)
            heads.add(head)
        else:
            oid(head)
        with ws.open(directory, True) as fd:
            info = os.fstat(fd)
            locations[name] = (admin, head, info.st_dev, info.st_ino)
    require(len({value[2:] for value in locations.values()}) == len(locations))
    return locations


def checkout(ws, task, tree):
    name = task["worktree"]
    require(re.fullmatch("[a-z0-9_-]{1,64}", name))
    directory = ".team/worktrees/" + name
    absolute = ws.path + "/" + directory
    boundary = task["boundaries"][-1]
    record = json.loads(ws.read(".team/task-branches/" + name + "/_single"))
    require(record == dict(task_id=boundary["task_id"], branch=boundary["branch"],
                           repository=ws.path + "/.git", worktree=absolute))
    head = "ref: refs/heads/" + boundary["branch"]
    admin, registered, _, _ = registrations(ws)[name]
    require(registered == head)
    require(ws.names(".team/task-branches/" + name) == ["_single"])
    idle(ws, admin)
    index = ws.read(admin + "/index", 16 * MIB)
    require(index_entries(index) == tree)
    remaining = tree.copy()
    total = 0
    for full, info in ws.files(directory):
        path = full[len(directory) + 1:]
        if path == ".git":
            continue
        mode, blob = remaining.pop(path)
        require(bool(info.st_mode & 0o100) == (mode == "100755"))
        total += info.st_size
        require(total <= 256 * MIB)
        content = ws.read(full, 8 * MIB)
        require(hashlib.sha1(b"blob %d\0" % len(content) + content).hexdigest() == blob)
    require(not remaining)
    return admin, index


def idle(ws, path):
    blocked = {"MERGE_HEAD", "MERGE_MSG", "AUTO_MERGE", "REBASE_HEAD", "CHERRY_PICK_HEAD",
               "REVERT_HEAD", "BISECT_START", "rebase-apply", "rebase-merge", "sequencer",
               "config.worktree", "shallow", "locked", "refs.lock", "SQUASH_MSG"}
    for name in ws.names(path):
        require(name not in blocked and (not name.endswith(".lock") or name == "jgt-boundary.lock"))


def execution_run(ws, name):
    require(name not in ("", ".", "..") and "/" not in name)
    data = ws.read(".team/runs/" + name + "/events.jsonl", 16 * MIB)
    starts = 0
    for line in records(data):
        event = json.loads(line)
        require(event["event"] != "run_finished")
        if event["event"] == "run_started":
            require(event["planning"] is False)
            starts += 1
    require(starts == 1)
    return hashlib.sha256(data).hexdigest()


def state(ws, request):
    idle(ws, ".git")
    require(not {"branches.lock", "reftable", "config.worktree", "modules"} & set(ws.names(".git")))
    require(not {"grafts", "attributes", "sparse-checkout"} & set(ws.names(".git/info")))
    with ws.open("", True) as root:
        require(os.path.samestat(os.fstat(root), os.stat(ws.path, follow_symlinks=False)))
        for child in os.listdir(root):
            if child in (".git", ".team"):
                continue
            info = os.stat(child, dir_fd=root, follow_symlinks=False)
            require(not stat.S_ISLNK(info.st_mode))
            if stat.S_ISDIR(info.st_mode):
                require(".git" not in ws.names(child))
    runs = []
    for task in (request["target"], request["sibling"]):
        if task:
            runs.append(execution_run(ws, task["run"]))
            branch(task["boundaries"][-1]["branch"])
            require(re.fullmatch("JGT-[1-9][0-9]*", task["key"]))
    source_index = ws.read(".git/index", 16 * MIB)
    for path in index_entries(source_index):
        path = path.casefold()
        require(all(part not in ("", ".", "..") for part in path.split("/")))
        require(path not in (".team", ".team/worktrees") and not path.startswith(".team/worktrees/"))
    return (config(ws, request["repository"]), references(ws), ws.line(".git/HEAD"), runs,
            source_index, registrations(ws), object_state(ws))


class IncompleteMaterial(ValueError):
    pass


def changes(objects, trees, original):
    try:
        return comparisons(objects, trees, original)
    except (ValueError, KeyError, OSError) as error:
        raise IncompleteMaterial() from error


def sensitive_material(text):
    if sensitive_fields(text):
        return True
    if "\\u" not in text:
        return False
    decoded = re.sub(r"\\u([0-9a-fA-F]{4})", lambda match: chr(int(match[1], 16)), text)
    return sensitive_fields(decoded)


def sensitive_fields(text):
    return re.search(
        r"\b(?:auths?|_auth|identitytoken|registrytoken|credhelpers|credsstore|kty)[\"']?\s*[:=]|"
        r"-----BEGIN [^-]*PRIVATE KEY(?: BLOCK)?-----|PuTTY-User-Key-File-|"
        r"(?:npm_|glpat-|sk_live_|rk_live_)[a-z0-9_-]{16,}|eyJ[\w-]+\.eyJ[\w-]+\.[\w-]+|"
        r"(?:AKIA|ASIA)[A-Z0-9]{16}|gh[pousr]_[a-z0-9]{20,}|github_pat_[a-z0-9_]{20,}|"
        r"AIza[\w-]{35}|sk-[\w-]{20,}|xox[baprs]-[\w-]+|"
        r"(?:bearer|basic)\s+[a-z0-9_./+=-]{8,}|[a-z]{1,32}://[^/\s:@]+:[^/\s@]+@|"
        r"(?:password|passwd|secret(?:[_-]?access[_-]?key)?|token|api[_-]?key|access[_-]?key(?:_id)?|private[_-]?key|"
        r"client-key-data|accountkey|authorization)[\"']?\s*[:=]\s*[\"']?[^\s\"',;]+",
        text, re.IGNORECASE)


def comparisons(objects, trees, original):
    def material(entry):
        if entry is None:
            return None
        mode, blob = entry
        text = objects.read(blob, "blob").decode()
        require(all(ch.isprintable() or ch.isspace() or ord(ch) >= 128 for ch in text))
        require(not sensitive_material(text))
        require(not text.startswith("version https://git-lfs.github.com/spec/"))
        require(not re.search(r"(?m)^(<<<<<<< |>>>>>>> |[|]{7} )", text))
        return dict(mode=mode, blob=blob, content=text)

    result = []
    size = 0
    for path in sorted(set().union(*trees)):
        values = [tree.get(path) for tree in trees]
        if len(set(values)) == 1:
            continue
        base, first, second, final = map(material, values)
        ancestor = material(original.get(path))
        diverged = first != second and first != ancestor and second != ancestor
        item = dict(path=path, original=ancestor, default=base, reviewed=first,
                    second_parent=second, integrated=final, diverged=diverged,
                    resolution=final != first and final != second)
        size += len(json.dumps(item))
        require(size <= 7 * MIB)
        result.append(item)
    for tree in trees[:-1]:
        require(tree != trees[-1])
    return result


def prove(request, get, ws, objects):
    provenance = provider(request, get)
    repo_id, default, base, merged, pr_id, merged_at = provenance
    before = state(ws, request)
    refs = before[1]
    require(before[2] == "ref: refs/heads/" + default)
    oid(refs["refs/heads/" + default])
    target = request["target"]
    sibling = request["sibling"]
    boundary = target["boundaries"][-1]
    reviewed = boundary["commit_id"]
    local = refs["refs/heads/" + boundary["branch"]]
    require(local == merged)
    require(refs["refs/remotes/origin/HEAD"] == "ref: refs/remotes/origin/" + default)
    require(refs["refs/remotes/origin/" + default] == base)
    source = refs["refs/heads/" + default]
    require(objects.ancestor(source, base))
    if source != base:
        objects.tree(objects.commit(source)["tree"])
    plans = history(objects, refs, target)
    original = plans[0]["plan"]["base_commit"]
    require(objects.ancestor(original, base))
    require(not objects.ancestor(plans[0]["commits"][0]["commit"], base, original))
    second = base
    other_plans = []
    other = None
    if sibling:
        other_plans = history(objects, refs, sibling)
        require(original == base == other_plans[0]["plan"]["base_commit"])
        source = sibling["boundaries"][-1]
        second = source["commit_id"]
        require(refs["refs/heads/" + source["branch"]] == second)
        other = [second, sibling["tree"]]
    else:
        require(original != base)
    commit = objects.commit(merged)
    require(commit["parents"] == [reviewed, second])
    trees = [objects.tree(objects.commit(head)["tree"]) for head in (base, reviewed, second, merged)]
    checkouts = [(target, trees[3])]
    if sibling:
        checkouts.append((sibling, trees[2]))
    initial = [checkout(ws, task, tree) for task, tree in checkouts]
    delta = changes(objects, trees, objects.tree(objects.commit(original)["tree"]))
    integration = dict(reviewed_commit=reviewed, reviewed_tree=target["tree"],
                       default_commit=base, default_tree=objects.commit(base)["tree"],
                       sibling=other, local_head=local, source_head=merged,
                       integrated_tree=commit["tree"], parents=commit["parents"])
    require(provider(request, get) == provenance)
    require(initial == [checkout(ws, task, tree) for task, tree in checkouts])
    require(state(ws, request) == before)
    return dict(request, run_digests=before[3], repository_id=repo_id, default_branch=default,
                sibling_pr_id=pr_id, sibling_merged_at=merged_at, integration=integration,
                history=plans, sibling_history=other_plans, changes=delta)


def inspect(request, get):
    require(request["workspace"] != "/tmp")
    ws = Workspace(request["workspace"])
    try:
        return inspect_workspace(ws, request, get)
    finally:
        os.close(ws.root)


def inspect_workspace(ws, request, get):
    with ws.open(".git/jgt-boundary.lock") as lock, tempfile.TemporaryDirectory(dir="/tmp") as dest:
        fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
        require(not dest.startswith(ws.path + "/"))
        lock_info = os.fstat(lock)
        os.mkdir(dest + "/refs")
        os.mkdir(dest + "/objects")
        with open(dest + "/HEAD", "x") as head:
            head.write("ref: refs/heads/inspection\n")
        before = state(ws, request)
        copy_objects(ws, dest, before[-1])
        with subprocess.Popen([GIT, "--git-dir=" + dest, "cat-file", "--batch"],
                              env=ENV, cwd=dest, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL) as process:
            try:
                result = prove(request, get, ws, Objects(process))
            finally:
                process.stdin.close()
                process.wait(timeout=2)
            require(process.returncode == 0 and before == state(ws, request))
            with ws.open(".git/jgt-boundary.lock") as current:
                require(os.path.samestat(lock_info, os.fstat(current)))
            return result


def timeout(*args):
    raise TimeoutError()


def main():
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(48)
    resource.setrlimit(resource.RLIMIT_AS, (1536 * MIB, 1536 * MIB))
    resource.setrlimit(resource.RLIMIT_FSIZE, (384 * MIB, 384 * MIB))
    resource.setrlimit(resource.RLIMIT_CPU, (30, 30))
    try:
        data = json.dumps(inspect(json.load(sys.stdin), github))
    except IncompleteMaterial:
        data = json.dumps(None)
    require(len(data) <= 8 * MIB)
    print(data)


if __name__ == "__main__":
    main()
