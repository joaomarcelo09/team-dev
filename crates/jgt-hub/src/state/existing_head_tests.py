import copy
from pathlib import Path


def git(path, *args):
    command = [GIT, "-C", str(path), "-c", "maintenance.auto=false", "-c", "gc.auto=0",
               "-c", "maintenance.pack-refs.enabled=false", "-c", "gc.packRefs=false", *args]
    return subprocess.check_output(command, env=ENV, stderr=subprocess.DEVNULL).decode().strip()


def fixture(root, sibling):
    git(root, "init", "-b", "main")
    git(root, "config", "user.name", "Fixture")
    git(root, "config", "user.email", "fixture@example.invalid")
    git(root, "remote", "add", "origin", "https://github.com/team/project.git")
    (root / ".git/jgt-boundary.lock").touch()
    (root / "file").write_text("original\n")
    (root / "deleted").write_text("gone\n")
    (root / ".gitignore").write_text("ignored\n")
    git(root, "add", ".")
    git(root, "commit", "-m", "original")
    prior = git(root, "rev-parse", "HEAD")
    git(root, "commit", "--allow-empty", "-m", "refresh")
    original = git(root, "rev-parse", "HEAD")

    def reviewed(number):
        name = f"jgt-{number}"
        branch = "jgt/" + name
        directory = root / ".team/worktrees" / name
        git(root, "worktree", "add", "-b", branch, str(directory), original)
        run = root / ".team/runs" / name
        run.mkdir(parents=True)
        (run / "events.jsonl").write_text(json.dumps(dict(event="run_started", planning=False)) + "\n")
        identity = root / ".team/task-branches" / name
        identity.mkdir(parents=True)
        (identity / "_single").write_text(json.dumps(dict(task_id=name, branch=branch,
            repository=str(root / ".git"), worktree=str(directory))))
        (directory / name).write_text("reviewed\n")
        git(directory, "add", name)
        git(directory, "commit", "-m", "reviewed")
        head = git(directory, "rev-parse", "HEAD")
        tree = git(directory, "rev-parse", "HEAD^{tree}")
        prefix = f"refs/jgt/{name}/commit-plan/epochs/000001/"
        git(root, "update-ref", prefix + "base", prior)
        git(root, "update-ref", prefix + "rounds/000001-000001/start", git(root, "rev-parse", prior + "^{tree}"))
        prefix = f"refs/jgt/{name}/commit-plan/epochs/000002/"
        git(root, "update-ref", prefix + "base", original)
        git(root, "update-ref", prefix + "commits/000001", head)
        rounds = prefix + "rounds/000001-000001/"
        git(root, "update-ref", rounds + "start", git(root, "rev-parse", original + "^{tree}"))
        git(root, "update-ref", rounds + "end", tree)
        boundary = dict(task_id=name, cycle=1, round=1, branch=branch, commit_id=head)
        return dict(event_id=1, worktree=name, key=name.upper(), tree=tree, boundaries=[boundary], run=name,
                    binding=name, updated_at=1, reviews=[dict(decision="approved", worker=name,
                    findings=[], round=1, at=1, scope=dict(kind="full", reviewed="all"))])

    target = reviewed(1)
    other = reviewed(2) if sibling else None
    if not sibling:
        (root / "base").write_text("default\n")
        git(root, "add", "base")
        git(root, "commit", "-m", "new base")
    base = git(root, "rev-parse", "HEAD")
    git(root, "update-ref", "refs/remotes/origin/main", base)
    git(root, "symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main")
    path = root / ".team/worktrees/jgt-1"
    second = other["boundaries"][0]["commit_id"] if sibling else base
    git(path, "merge", "--no-commit", second)
    git(path, "rm", "deleted")
    (path / "file").write_text("resolution\n")
    (path / "file").chmod(0o755)
    git(path, "commit", "-am", "integration")
    merged = git(path, "rev-parse", "HEAD")
    repo = "repos/team/project"
    api = "https://api.github.com/" + repo
    identity = dict(full_name="team/project", id=43, default_branch="main", url=api)
    responses = {repo: identity}

    def live(name, value):
        responses[repo + "/branches/" + urllib.parse.quote(name, safe="")] = dict(
            name=name, protected=False, commit=dict(sha=value, url=api + "/commits/" + value))

    live("main", base)
    live("jgt/jgt-1", merged)
    if sibling:
        live("jgt/jgt-2", second)
        responses[repo + "/pulls/1"] = dict(number=1, id=31, url=api + "/pulls/1", state="closed",
            merged=True, merged_at="2026-01-01T00:00:00Z", merge_commit_sha=merged,
            base=dict(repo=identity.copy(), ref="jgt/jgt-1", sha=target["boundaries"][0]["commit_id"]),
            head=dict(repo=identity.copy(), ref="jgt/jgt-2", sha=second))
    return dict(provider="github.com", workspace=str(root), target=target, sibling=other, repository="team/project",
                coordinator="test", execution_plan="plan", merged_sibling_pr=1 if sibling else None), responses


def rejected(operation):
    try:
        operation()
    except (ValueError, OSError, KeyError, subprocess.SubprocessError):
        return
    raise AssertionError("unexpected eligibility")


def snapshot(root):
    return {str(p): (p.stat().st_mode, p.read_bytes()) for p in root.rglob("*") if p.is_file()}


def topology_refusals(root, request, responses, result):
    integration = result["integration"]
    first, second = integration["parents"]
    original = result["history"][0]["plan"]["base_commit"]
    tree = integration["integrated_tree"]
    replacement = git(root, "commit-tree", integration["reviewed_tree"], "-p", original, "-m", "substitute")
    branch_path = root / ".git/refs/heads/jgt/jgt-1"
    saved = branch_path.read_bytes()
    for parents in [(second, first), (first, second, original), (replacement, second),
                    (first, replacement), (first,)]:
        args = [value for parent in parents for value in ("-p", parent)]
        merged = git(root, "commit-tree", tree, *args, "-m", "other")
        branch_path.write_text(merged + "\n")
        changed = copy.deepcopy(responses)
        commit = changed["repos/team/project/branches/jgt%2Fjgt-1"]["commit"]
        commit.update(sha=merged, url="https://api.github.com/repos/team/project/commits/" + merged)
        if request["sibling"]:
            changed["repos/team/project/pulls/1"]["merge_commit_sha"] = merged
        rejected(lambda: inspect(request, changed.__getitem__))
    branch_path.write_bytes(saved)
    changed = copy.deepcopy(request)
    changed["target"]["tree"] = tree
    rejected(lambda: inspect(changed, responses.__getitem__))
    calls = []

    def stale(endpoint):
        calls.append(endpoint)
        if calls.count(endpoint) > 1 and endpoint.endswith("/main"):
            raise KeyError()
        return responses[endpoint]

    rejected(lambda: inspect(request, stale))
    assert calls.count("repos/team/project/branches/main") == 2


def changed_objects(root, request, responses, result):
    objects = root / ".git/objects"
    head = result["integration"]["reviewed_commit"]
    for path in (objects, objects / head[:2] / head[2:], objects / "info/alternates"):
        calls = 0
        saved = root / "saved-object"

        def mutate(endpoint):
            nonlocal calls
            if endpoint == "repos/team/project":
                calls += 1
                if calls == 2:
                    if path.name == "alternates":
                        path.write_text("/tmp")
                    else:
                        path.rename(saved)
            return responses[endpoint]

        rejected(lambda: inspect(request, mutate))
        assert calls == 2
        if saved.exists():
            saved.rename(path)
        else:
            path.unlink()


def overlapping_checkouts(root, request, responses):
    index = root / ".git/index"
    saved = index.read_bytes()
    blob = git(root, "rev-parse", "HEAD:file")
    git(root, "update-index", "--add", "--cacheinfo", "100644", blob, ".team/worktrees/jgt-1/file")
    rejected(lambda: inspect(request, responses.__getitem__))
    index.write_bytes(saved)
    alias = root / ".team/worktrees/alias"
    alias.symlink_to(alias.parent / "jgt-1")
    admin = root / ".git/worktrees/alias"
    admin.mkdir()
    (admin / "gitdir").write_text(str(alias / ".git"))
    (admin / "HEAD").write_text("ref: refs/heads/other")
    (admin / "commondir").write_text("../..")
    rejected(lambda: inspect(request, responses.__getitem__))
    alias.unlink()
    alias.mkdir()
    (alias / ".git").write_text("gitdir: " + str(admin.parent / "jgt-1"))
    rejected(lambda: inspect(request, responses.__getitem__))
    (alias / ".git").unlink()
    alias.rmdir()
    for file in admin.iterdir():
        file.unlink()
    admin.rmdir()


def incomplete_material():
    class Binary:
        def read(self, value, kind):
            return b"a\0b"

    tree = {"name": ("100644", "a" * 40)}
    rejected(lambda: changes(Binary(), [{}, tree, {}, tree], {}))
    rejected(lambda: changes(Binary(), [tree, tree, tree, tree], tree))
    for name in (".ssh", "id_ed25519", "gcloud", ".kube", ".docker", "application_default_credentials.json",
                 ".config/helm/registry/config.json", "helm/repositories.yaml", "signing.jwk", "jwks.json"):
        prefix, _, component = name.rpartition("/")
        try:
            safe_name(component, prefix + "/")
        except IncompleteMaterial:
            continue
        raise AssertionError("sensitive path accepted")

    class Sensitive:
        def read(self, value, kind):
            return marker if value == "a" * 40 else b"ordinary"

    key_header = b"-----BEGIN OPENSSH"
    registry = {"auths": {"registry.invalid": {"auth": "placeholder"}}}
    keys = [{"kty": kind, parameter: "placeholder"} for kind, parameter in
            (("RSA", "d"), ("RSA", "p"), ("EC", "d"), ("OKP", "d"), ("oct", "k"))]
    for marker in (key_header + b" PRIVATE KEY-----", b"api_key=" + b"placeholder",
                   b"Bearer " + b"placeholder", b"password: " + b"placeholder",
                   json.dumps(registry).encode(), br'{"\u0061uths": {}}',
                   br'{"\u006bty":"EC","d":"placeholder"}',
                   *(json.dumps({"keys": [key]}).encode() for key in keys)):
        for position in range(5):
            versions = [{"name": ("100644", letter * 40)} for letter in "bcdef"]
            versions[position] = tree
            if position == 0:
                versions[3] = {}
            try:
                changes(Sensitive(), versions[:4], versions[4])
            except IncompleteMaterial as error:
                assert not str(error)
                continue
            raise AssertionError("sensitive material accepted")


def packed_receipt(root, receipt, saved, request, responses, result):
    packed = root / ".git/packed-refs"
    header = b"# pack-refs with: peeled fully-peeled sorted "
    record = saved.strip() + b" " + str(receipt.relative_to(root / ".git")).encode() + b"\n"
    packed.write_bytes(header + b"\n" + record)
    assert inspect(request, responses.__getitem__) == result
    for separator in ("\v", "\f", "\r", "\x1c", "\x1d", "\x1e", "\x85", "\u2028", "\u2029"):
        packed.write_bytes(header + separator.encode() + record)
        rejected(lambda: inspect(request, responses.__getitem__))
    for data in (record.rstrip(), record + record, b"^" + saved + record, record + b"^" + saved,
                 record + b"# hidden\n", record + saved.strip() + b" refs/tags/../bad\n",
                 record + saved.strip() + b" refs/heads/main\n"):
        rejected(lambda: packed_references(data))
    packed.unlink()


def missing_receipt_stage(root, receipt, original):
    if str(receipt) in original:
        return "ReceiptLost"
    packed = original.get(str(root / ".git/packed-refs"))
    name = str(receipt.relative_to(root / ".git"))
    if packed and name in packed_references(packed[1]):
        return "ReceiptPacked"
    return "ReceiptMissing"


def regression(root, sibling):
    global stage
    request, responses = fixture(root, sibling)
    original = snapshot(root)
    result = inspect(request, responses.__getitem__)
    assert original == snapshot(root)
    changed_objects(root, request, responses, result)
    overlapping_checkouts(root, request, responses)
    files = {item["path"]: item for item in result["changes"]}
    assert files["file"]["resolution"] and files["file"]["integrated"]["mode"] == "100755"
    assert files["deleted"]["integrated"] is None
    assert files["jgt-1"]["default"] is None
    if sibling:
        assert files["jgt-2"]["reviewed"] is None
        for field in ("number", "id", "merged", "merged_at", "merge_commit_sha", "base.ref", "head.ref",
                      "base.sha", "head.sha", "head.repo.id", "base.repo.full_name", "url", "state"):
            changed = copy.deepcopy(responses)
            item = changed["repos/team/project/pulls/1"]
            parts = field.split(".")
            for part in parts[:-1]:
                item = item[part]
            item[parts[-1]] = None
            rejected(lambda: provider(request, changed.__getitem__))
    for key in responses:
        changed = responses.copy()
        del changed[key]
        rejected(lambda: provider(request, changed.__getitem__))
    for branch_name in ("main", "jgt%2Fjgt-1"):
        changed = copy.deepcopy(responses)
        commit = changed["repos/team/project/branches/" + branch_name]["commit"]
        commit.update(sha="a" * 40, url="https://api.github.com/repos/team/project/commits/" + "a" * 40)
        rejected(lambda: inspect(request, changed.__getitem__))
    changed = copy.deepcopy(responses)
    changed["repos/team/project/branches/jgt%2Fjgt-1"]["protected"] = True
    rejected(lambda: provider(request, changed.__getitem__))
    path = root / ".team/worktrees/jgt-1"
    admin = root / ".git/worktrees/jgt-1"
    prefix = root / ".git/refs/jgt/jgt-1/commit-plan/epochs/000002"
    receipt = prefix / "commits/000001"
    stage = "ReceiptRead"
    try:
        saved_receipt = receipt.read_bytes()
    except FileNotFoundError:
        stage = missing_receipt_stage(root, receipt, original)
        raise
    except PermissionError:
        stage = "ReceiptPermission"
        raise
    stage = "Regression"
    assert original[str(receipt)][1] == saved_receipt
    assert saved_receipt == (result["integration"]["parents"][0] + "\n").encode()
    receipt.unlink()
    rejected(lambda: inspect(request, responses.__getitem__))
    packed_receipt(root, receipt, saved_receipt, request, responses, result)
    receipt.write_bytes(saved_receipt)
    for file, data in [
        (root / ".team/runs/jgt-1/events.jsonl", b"{}"),
        (path / "file", b"dirty"), (path / "ignored", b"ignored"), (path / "untracked", b"extra"),
        (path / ".git", b"gitdir: /tmp"), (admin / "MERGE_HEAD", b""), (admin / "index.lock", b""),
        (admin / "HEAD", b"ref: refs/heads/main"), (admin / "index", b"wrong"),
        (root / ".git/HEAD", b"ref: refs/heads/jgt/jgt-1"),
        (root / ".git/objects/info/alternates", b"/tmp"), (root / ".git/info/grafts", b""),
        (receipt, (prefix / "base").read_bytes()), (prefix / "commits/000002", saved_receipt),
        (prefix.parent / "000001/rounds/000001-000001/end", saved_receipt),
        (prefix / "base", b"a" * 40), (prefix / "rounds/000001-000001/end", b"a" * 40),
        (root / ".team/task-branches/jgt-1/_single", b"{}"),
    ]:
        previous = file.read_bytes() if file.exists() else None
        file.write_bytes(data)
        rejected(lambda: inspect(request, responses.__getitem__))
        assert file.read_bytes() == data
        if previous is None:
            file.unlink()
        else:
            file.write_bytes(previous)
    config_file = root / ".git/config"
    saved = config_file.read_text()
    for extra in ["[include]\npath=/tmp", "[core]\nfsmonitor=bad", "[core]\nhooksPath=bad",
                  '[filter "bad"]\nclean=bad', '[remote "origin"]\nurl=elsewhere']:
        config_file.write_text(saved + extra + "\n")
        rejected(lambda: inspect(request, responses.__getitem__))
    for separator in ("\v", "\f", "\r", "\x1c", "\x85", "\u2028", "\u2029"):
        config_file.write_text('# hidden' + separator + '[remote "origin"]' + separator +
                               'url=https://github.com/team/project.git\n')
        rejected(lambda: inspect(request, responses.__getitem__))
    config_file.write_text(saved)
    (path / "link").symlink_to(root)
    rejected(lambda: inspect(request, responses.__getitem__))
    (path / "link").unlink()
    (root / ".git/refs/replace").mkdir()
    rejected(lambda: inspect(request, responses.__getitem__))
    assert original == snapshot(root)
    (root / ".git/refs/replace").rmdir()
    topology_refusals(root, request, responses, result)
    incomplete_material()
    git(root, "repack", "-ad")
    index = next((root / ".git/objects/pack").glob("*.idx"))
    index.chmod(0o444)
    packed = snapshot(root)
    assert inspect(request, responses.__getitem__) == result
    assert snapshot(root) == packed
    saved_index = root / ".team/saved-index"
    index.rename(saved_index)
    try:
        rejected(lambda: inspect(request, responses.__getitem__))
    finally:
        saved_index.rename(index)
    assert snapshot(root) == packed
    assert inspect(request, responses.__getitem__) == result
    assert snapshot(root) == packed
    return result


stage = "Regression"
try:
    with tempfile.TemporaryDirectory(dir="/tmp") as directory:
        print(json.dumps(regression(Path(directory), json.load(sys.stdin))))
except Exception as error:
    lines = []
    frame = error.__traceback__
    while frame:
        if frame.tb_frame.f_code.co_filename == "<string>":
            lines.append(frame.tb_lineno)
        frame = frame.tb_next
    print(json.dumps([stage, lines]))
