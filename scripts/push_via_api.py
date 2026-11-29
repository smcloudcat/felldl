#!/usr/bin/env python3
"""通过 GitHub Git Data API 推送本地最新 commit。

这是 git push 直连 GitHub 不稳定时的备用路径。
用法: python scripts/push_via_api.py <repo_dir> <owner/repo> <branch>
令牌优先读取 GITHUB_TOKEN，其次读取 <repo_dir>/dist/.ghtok；令牌不会打印。
"""
import base64
import json
import os
import subprocess
import sys
import urllib.error
import urllib.request
from pathlib import Path


def fail(message):
    raise SystemExit(message)


if len(sys.argv) != 4:
    fail("用法: python scripts/push_via_api.py <repo_dir> <owner/repo> <branch>")

repo_dir = Path(sys.argv[1]).resolve()
slug = sys.argv[2]
branch = sys.argv[3]
if not (repo_dir / ".git").exists():
    fail(f"不是 Git 仓库: {repo_dir}")
if slug.count("/") != 1 or any(not part for part in slug.split("/")):
    fail("仓库参数必须是 owner/repo")
if not branch:
    fail("分支名不能为空")

token = os.environ.get("GITHUB_TOKEN", "").strip()
if not token:
    token_file = repo_dir / "dist" / ".ghtok"
    if not token_file.is_file():
        fail("找不到 GITHUB_TOKEN 或 dist/.ghtok")
    token = token_file.read_text(encoding="utf-8").strip()
if not token:
    fail("GitHub token 为空")

api = f"https://api.github.com/repos/{slug}"


def call(method, url, payload=None):
    data = json.dumps(payload).encode() if payload is not None else None
    request = urllib.request.Request(url, data=data, method=method)
    request.add_header("Authorization", f"Bearer {token}")
    request.add_header("Accept", "application/vnd.github+json")
    if data:
        request.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(request, timeout=40) as response:
            return json.loads(response.read().decode() or "{}")
    except urllib.error.HTTPError as error:
        body = error.read().decode(errors="replace")[:600]
        raise SystemExit(f"GitHub API HTTP {error.code}: {body}") from error
    except urllib.error.URLError as error:
        raise SystemExit(f"GitHub API 网络错误: {error.reason}") from error


def git(*args):
    return subprocess.run(
        ["git", *args],
        cwd=repo_dir,
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()


message = git("log", "-1", "--format=%B")
changed = git("diff", "--name-only", "HEAD~1", "HEAD").splitlines()
deleted = git("diff", "--name-status", "HEAD~1", "HEAD").splitlines()
deletions = {line.split("\t", 1)[1] for line in deleted if line.startswith("D\t")}
if not changed:
    fail("HEAD 与 HEAD~1 之间没有文件改动")

remote_head = call("GET", f"{api}/git/ref/heads/{branch}")["object"]["sha"]
print("remote head:", remote_head)
print("local head: ", git("rev-parse", "HEAD"))
print("files:", changed)

entries = []
for relative_path in changed:
    if relative_path in deletions:
        entries.append(
            {"path": relative_path, "mode": "100644", "type": "blob", "sha": None}
        )
        continue

    path = repo_dir / relative_path
    blob = call(
        "POST",
        f"{api}/git/blobs",
        {
            "content": base64.b64encode(path.read_bytes()).decode(),
            "encoding": "base64",
        },
    )
    mode = "100755" if path.stat().st_mode & 0o111 else "100644"
    entries.append(
        {"path": relative_path, "mode": mode, "type": "blob", "sha": blob["sha"]}
    )
    print("  blob", relative_path, blob["sha"][:10])

base_tree = call("GET", f"{api}/git/commits/{remote_head}")["tree"]["sha"]
tree = call("POST", f"{api}/git/trees", {"base_tree": base_tree, "tree": entries})
commit = call(
    "POST",
    f"{api}/git/commits",
    {"message": message, "tree": tree["sha"], "parents": [remote_head]},
)
print("new commit:", commit["sha"])
call("PATCH", f"{api}/git/refs/heads/{branch}", {"sha": commit["sha"], "force": False})
print("pushed ->", branch)
