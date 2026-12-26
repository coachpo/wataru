"""卸载 Xcode 在本次测试的临时用户目录中挂载的只读 Metal 工具链。"""

from pathlib import Path
import subprocess
import sys


def detach(user):
    work = user.parent if user.name == "user" else user
    if work.parent != Path("/private/tmp") or not work.name.startswith("wataru"):
        raise ValueError(f"不是 Wataru 临时测试目录：{work}")
    mounts = user / "Library/Developer/DVTDownloads/MetalToolchain/mounts"
    if mounts.resolve() != mounts:
        raise ValueError(f"工具链目录不能经过符号链接：{mounts}")
    for point in mounts.glob("*"):
        if point.is_symlink() or not point.is_mount():
            continue
        if not (point / "Metal.xctoolchain").is_dir():
            raise ValueError(f"不是 Metal 工具链挂载点：{point}")
        subprocess.run(["/usr/bin/hdiutil", "detach", point], check=True)


if __name__ == "__main__":
    detach(Path(sys.argv[1]))
