"""原生测试和分发包必须加载同一套内核、线路及分流数据。"""

import argparse
from pathlib import Path
import shutil


ROOT = Path(__file__).resolve().parents[2]


def sources():
    for name in ("client.js", "desktop.js", "daemon.js", "server.js", "package.json"):
        yield ROOT / "core" / name
    yield ROOT / "rules/database.json"
    for directory in ("core/src", "networking"):
        for path in (ROOT / directory).rglob("*.js"):
            if path.name.endswith(".test.js"):
                continue
            if any(part in {"test", "tests", "node_modules"} or part.startswith(".")
                   for part in path.relative_to(ROOT).parts):
                continue
            yield path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path)
    target = parser.parse_args().destination
    for source in sources():
        if source.is_symlink() or not source.is_file():
            raise SystemExit(f"打包源不是普通文件：{source}")
        output = target / source.relative_to(ROOT)
        output.parent.mkdir(exist_ok=True, parents=True)
        shutil.copyfile(source, output)


if __name__ == "__main__":
    main()
