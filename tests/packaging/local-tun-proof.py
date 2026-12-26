"""Verify the moved app's signed SOCKS worker chain on a private datagram pair."""
import argparse
from contextlib import contextmanager, ExitStack
import importlib.util
import json
import os
from pathlib import Path
import platform
import select
import subprocess
import sys
import tempfile


HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location(
    "frames", HERE.parents[1] / "networking/local-tun/stack/tests/utun.py")
frames = importlib.util.module_from_spec(spec)
spec.loader.exec_module(frames)


def receipt(worker):
    assert select.select([worker.stdout], [], [], 8)[0], "worker did not respond"
    return json.loads(worker.stdout.readline())


@contextmanager
def listener(node, port, env):
    with subprocess.Popen([node, frames.POLICY, "listener", str(port)], env=env,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0) as worker:
        try:
            ready = receipt(worker)
            assert ready["pid"] == worker.pid and ready["openedAtMs"] > 0
            yield worker, ready
        finally:
            worker.stdin.close()
            try:
                status = worker.wait(4)
            except subprocess.TimeoutExpired:
                worker.kill()
                raise
            assert status == 0 and not worker.stdout.read(1), "worker failure or extra attempt"


def transfer(dev, worker, seq, accepted):
    # These are virtual IP frames. The fixture never dials the encoded target.
    flow = frames.Flow(49000 + seq, "192.0.2.111")
    body = os.urandom(64)
    frames.exercise(dev, [(flow, body)])
    assert flow.received == (b"OK:" + body if accepted else b"")
    assert receipt(worker) == {"hello": True, "afterHello": 10 + len(body) if accepted else 0}


def verify(bundle, root):
    env = {"PATH": "/usr/bin:/bin", "LANG": "en_US.UTF-8", "HOME": str(root),
           "CFFIXED_USER_HOME": str(root), "TMPDIR": str(root), "XDG_STATE_HOME": str(root),
           "TUNNEL_STATE_DIR": str(root / "state"), "TUNNEL_ENV": str(root / "unused")}
    if platform.machine() == "x86_64":
        env["NODE_OPTIONS"] = "--jitless"
    subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", bundle], env=env, check=True)
    helpers = bundle / "Contents/Helpers"
    args = argparse.Namespace(node=helpers / "node", stack=helpers / "local-tun-stack")
    frames.POLICY = root / "proof.cjs"
    frames.POLICY.write_bytes((HERE / "local-tun-proof.cjs").read_bytes())

    @contextmanager
    def private_config(settings):
        with tempfile.NamedTemporaryFile("w", dir=root, encoding="utf-8") as file:
            json.dump(settings, file)
            file.flush()
            yield {**env, "WATARU_LOCAL_TUN_CONFIG_PATH": file.name}

    frames.worker_env = private_config
    with ExitStack() as servers:
        first, original = servers.enter_context(listener(args.node, 0, env))
        port = original["port"]

        def proof(worker, since):
            return dict(entries=[dict(id="proxy", port=port)], defaultEntry="proxy",
                        networks=["192.0.2.111/32"], protectForwarders=True,
                        workerProof=[dict(id="proxy", pid=worker.pid, openedAtMs=since)],
                        ownerHelper=str(helpers / "LocalTunOwner"))

        events = []
        with frames.worker(args, proof(first, original["openedAtMs"]), events, 4) as dev:
            transfer(dev, first, 1, True)
            # Keep the original PID alive but move its port to a second signed process.
            first.stdin.write(b"release\n")
            assert receipt(first) == {"released": True}
            other, fresh = servers.enter_context(listener(args.node, port, env))
            assert fresh["port"] == port and first.poll() is None
            transfer(dev, other, 2, False)
        assert [(e["entryID"], e["success"]) for e in events if e["event"] == "result"] == [
            ("proxy", True), ("proxy", False)]
        with frames.worker(args, proof(other, original["openedAtMs"])) as dev:
            transfer(dev, other, 3, False)
        with frames.worker(args, proof(other, fresh["openedAtMs"])) as dev:
            transfer(dev, other, 4, True)
    print("PASS signed worker proof: stale PID and stale lifetime expose only the SOCKS hello")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("bundle", type=Path)
    app = parser.parse_args().bundle.resolve(strict=True)
    if sys.platform != "darwin" or os.geteuid() == 0 or app.suffix != ".app" or "Applications" in app.parts:
        parser.error("test an isolated macOS application copy as an ordinary user")
    with tempfile.TemporaryDirectory(prefix="wataru-proof.", dir="/private/tmp") as tmp:
        verify(app, Path(tmp))
