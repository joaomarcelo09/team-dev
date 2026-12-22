import copy
from pathlib import Path


def git(path, *args):
    return subprocess.check_output([GIT, "-C", str(path), *args], env=ENV,
                                   stderr=subprocess.DEVNULL).decode().strip()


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
        git(root, "update-ref", prefix + "base", original)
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


def incomplete_material():
    class Binary:
        def read(self, value, kind):
            return b"a\0b"

    tree = {"name": ("100644", "a" * 40)}
    rejected(lambda: changes(Binary(), [{}, tree, {}, tree], {}))
    rejected(lambda: changes(Binary(), [tree, tree, tree, tree], tree))


def regression(root, sibling):
    request, responses = fixture(root, sibling)
    original = snapshot(root)
    result = inspect(request, responses.__getitem__)
    assert original == snapshot(root)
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
    prefix = root / ".git/refs/jgt/jgt-1/commit-plan/epochs/000001"
    for file, data in [
        (root / ".team/runs/jgt-1/events.jsonl", b"{}"),
        (path / "file", b"dirty"), (path / "ignored", b"ignored"), (path / "untracked", b"extra"),
        (path / ".git", b"gitdir: /tmp"), (admin / "MERGE_HEAD", b""), (admin / "index.lock", b""),
        (admin / "HEAD", b"ref: refs/heads/main"), (admin / "index", b"wrong"),
        (root / ".git/HEAD", b"ref: refs/heads/jgt/jgt-1"),
        (root / ".git/objects/info/alternates", b"/tmp"), (root / ".git/info/grafts", b""),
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
    packed = snapshot(root)
    assert inspect(request, responses.__getitem__) == result
    assert snapshot(root) == packed
    return result


with tempfile.TemporaryDirectory(dir="/tmp") as directory:
    print(json.dumps(regression(Path(directory), json.load(sys.stdin))))
