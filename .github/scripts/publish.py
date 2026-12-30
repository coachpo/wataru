"""由版本标签选定成功的主分支 CI，只发布本次新建并完整验过的草稿。"""

import json
import os
from pathlib import Path
import subprocess
import sys
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parent))
import packages


TAG = "v" + packages.VERSION
REPO = os.environ["GITHUB_REPOSITORY"]
SHA = os.environ["GITHUB_SHA"]


def api(path, *args):
    return json.loads(subprocess.check_output(["gh", "api", f"repos/{REPO}/{path}", *args]))


def check_tag():
    if os.environ["GITHUB_REF"] != f"refs/tags/{TAG}" or api(f"commits/refs/tags/{TAG}")["sha"] != SHA:
        raise SystemExit("标签与 VERSION 或受验提交不符")


def check_new():
    check_tag()
    pages = api("releases?per_page=100", "--paginate", "--slurp")
    if any(release["tag_name"] == TAG for page in pages for release in page):
        raise SystemExit(f"{TAG} 已有 Release 或草稿，不覆盖")


def candidate():
    check_new()
    branch = os.environ["DEFAULT_BRANCH"]
    runs = api(f"actions/workflows/release.yml/runs?head_sha={SHA}&branch={branch}&status=success")
    for run in runs["workflow_runs"]:
        if (run["head_repository"]["full_name"] == REPO and run["head_branch"] == branch
                and run["event"] in ("push", "workflow_dispatch") and run["head_sha"] == SHA
                and run["conclusion"] == "success"):
            return run["id"]
    raise SystemExit("没有同一提交的成功主分支 CI，请先完成主分支构建")


def upload(release_id, path):
    # 按本次返回的草稿 ID 上传，绝不按标签查找后修改已有发布。
    url = f"https://uploads.github.com/repos/{REPO}/releases/{release_id}/assets?name={path.name}"
    headers = {"Authorization": "Bearer " + os.environ["GH_TOKEN"], "Content-Type": "application/octet-stream",
               "Content-Length": str(path.stat().st_size)}
    with path.open("rb") as stream:
        request = urllib.request.Request(url, data=stream, headers=headers, method="POST")
        with urllib.request.urlopen(request) as response:
            if response.status != 201:
                raise SystemExit(f"上传失败：{path.name}")


def publish(directory, run):
    check_new()
    names = [packages.filename(kind) for kind in packages.RELEASE]
    files = [directory / name for name in names]
    lines = [packages.checksum(path) for path in files]
    for path, line in zip(files, lines):
        sidecar = directory / (path.name + ".sha256")
        packages.compare(sidecar, line)
    packages.compare(directory / packages.MANIFEST, "".join(lines))
    assets = files + [directory / (name + ".sha256") for name in names] + [directory / packages.MANIFEST]
    expected = {path.name: "sha256:" + packages.checksum(path).split()[0] for path in assets}
    url = f"https://github.com/{REPO}/actions/runs"
    body = f"Commit: {SHA}\n\n[CI]({url}/{run}) · [Release]({url}/{os.environ['GITHUB_RUN_ID']})"
    body += (
        "\n\nLinux：按 CPU 选择 amd64 或 arm64。macOS：仅支持 Apple 芯片。"
        "\n\n**Wataru-local** 含正式 UU 服务描述，仅有 ad hoc 临时签名，"
        "未经 Developer ID 签名或 Apple 公证，可能被 macOS 阻止，不能用于系统扩展部署。"
        "\n\n下载对应安装包和同名 .sha256，在下载目录执行 "
        "`sha256sum -c <文件名>.sha256`（Linux）或 `shasum -a 256 -c <文件名>.sha256`（Mac）。"
    )
    draft = api("releases", "-f", f"tag_name={TAG}", "-f", f"target_commitish={SHA}",
                "-f", f"name=Wataru {TAG}", "-f", f"body={body}", "-F", "draft=true")
    release_id = draft["id"]
    for path in assets:
        upload(release_id, path)
    remote = api(f"releases/{release_id}")
    uploaded = {item["name"]: item["digest"] for item in remote["assets"] if item["state"] == "uploaded"}
    if (not remote["draft"] or remote["tag_name"] != TAG or len(remote["assets"]) != len(assets)
            or uploaded != expected):
        raise SystemExit("草稿或远程资产摘要不符，停止发布")
    check_tag()
    result = api(f"releases/{release_id}", "--method", "PATCH", "-F", "draft=false")
    print(result["html_url"])


if __name__ == "__main__":
    if sys.argv[1:] == ["candidate"]:
        with open(os.environ["GITHUB_OUTPUT"], "a") as out:
            print(f"run={candidate()}", file=out)
    elif sys.argv[1:] == ["publish"]:
        publish(Path("dist"), os.environ["CI_RUN"])
    else:
        raise SystemExit("用法：publish.py candidate | publish")
