"""Four-process checks used only by mac_linux.py --tunnel.

Keep the application path separate from the test coordinator's stdio. The
coordinator can stop/resume only its own disposable Linux TURN fixture.
"""
import contextlib
import http.client
import json
import os
from pathlib import Path
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import time

LO = "127.0.0.1"
LIMIT = 75  # Includes the RTC liveness window and fresh ICE negotiation.
PREFIX = b"started:"


def require(condition, note):
    if not condition:
        raise AssertionError(note)


def until(check, note, limit=LIMIT):
    deadline = time.monotonic() + limit
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(0.1)
    raise AssertionError("timed out: " + note)


def stage(project, root, lab):
    """No working tree mount, real config, login material or inherited Node flags."""
    token = secrets.token_urlsafe(32)
    for role, base, materials in (
        ("client", root, ("tls-ca.pem",)),
        ("server", lab, ("tls-server.pem", "tls-server-key.pem")),
    ):
        dst = base / "tunnel"
        dst.mkdir()
        (dst / "test" / "fixtures").mkdir(parents=True)
        for group in (role, "shared", "tunnel"):
            (dst / "src" / group).mkdir(parents=True)
            for path in (project / "src" / group).glob("*.js"):
                shutil.copyfile(path, dst / "src" / group / path.name)
        for entry in ("package.json", role + ".js"):
            shutil.copyfile(project / entry, dst / entry)
        for name in materials:
            shutil.copyfile(project / "test" / "fixtures" / name, dst / "test" / "fixtures" / name)
        (dst / "synthetic.token").write_text(token)


def running(proc):
    require(proc.poll() is None, f"process {proc.pid} exited: {proc.returncode}")


def mapping_port():
    # 40512 is an example, not a reserved port. Choose once per run: the
    # existing Node process must dial the same listener after RTC re-pairs.
    with socket.socket() as test:
        test.bind((LO, 0))
        return test.getsockname()[1]


def start_node(stack, base, work, env, stop, role, mapping=None):
    binary = shutil.which("node")
    require(binary and os.path.isabs(binary), "node must resolve to an absolute path")
    args = [binary, role + ".js", "--host", LO, "--token-file", "synthetic.token",
            "--max-connections", "1", "--heartbeat-timeout", "5000", "--connect-timeout", "6000"]
    if role == "server":
        port = 39821
        args += ["--allow-target", LO + ":8080", "--cert-file", "test/fixtures/tls-server.pem",
                 "--key-file", "test/fixtures/tls-server-key.pem"]
    else:
        port = 18080
        args += ["--target", LO + ":8080", "--server", f"{LO}:{mapping}",
                 "--ca-file", "test/fixtures/tls-ca.pem", "--server-name", "localhost"]
    path = work / (role + ".log")
    with path.open("wb") as log:
        proc = subprocess.Popen([*args, "--port", str(port)], cwd=base / "tunnel", env=env,
                                stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
    stack.callback(stop, proc)

    def listening():
        if proc.poll() is not None:
            raise AssertionError(f"{role} exited {proc.returncode}: {path.read_text()[-800:]}")
        return f"已监听 {LO}:{port}" in path.read_text()

    until(listening, f"Node {role} listening", 10)
    return proc


def status(cfg):
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(4)
        s.connect(str(cfg) + ".status.sock")
        with s.makefile("rb") as stream:
            return json.load(stream)


def linux_fds(proc):
    running(proc)
    return len(os.listdir(f"/proc/{proc.pid}/fd"))


def mac_fds(proc):
    running(proc)
    # Inspect only numeric FDs of our own two children; exclude cwd and text mappings.
    out = subprocess.check_output(["/usr/sbin/lsof", "-nP", "-a", "-p", str(proc.pid), "-Ff"],
                                  timeout=5, text=True)
    total = sum(line.startswith("f") and line[1:].isdigit() for line in out.splitlines())
    require(total > 2, "cannot count Mac process descriptors")
    return total


def reaped(cfg, *ports):
    for suffix in (".status.sock", ".status.lock"):
        require(not Path(str(cfg) + suffix).exists(), "leftover status file: " + suffix)
    for port in ports:
        with socket.socket() as test:
            test.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            test.bind((LO, port))
            test.listen()


def guest_control(turn, rust, node, cfg, requests, ended, accounts=None):
    """The control channel does not carry business requests or response bodies."""
    version = subprocess.check_output(["node", "--version"], text=True).strip()
    paused = False
    try:
        for line in sys.stdin:
            op = line.strip()
            running(turn)
            if op == "confirm" and accounts:
                require(set(accounts.challenges) == {"client"} and not accounts.confirm.is_set(),
                        "no open client QR challenge")
                accounts.confirm.set()
                print(json.dumps({"confirmed":True}),flush=True)
                continue
            if op == "pause":
                turn.send_signal(signal.SIGSTOP)
                paused = True
                proc_state = Path(f"/proc/{turn.pid}/status")
                until(lambda: "\nState:\tT" in proc_state.read_text(), "test TURN stopped", 3)
            elif op == "resume":
                turn.send_signal(signal.SIGCONT)
                paused = False
            elif op == "finish":
                return
            elif op != "sample":
                raise ValueError(op)
            snap = status(cfg)
            print(json.dumps({"rust": snap, "requests": requests.copy(), "ended": ended.copy(),
                              "fds": [linux_fds(node), linux_fds(rust)], "node": version,
                              "pids": [node.pid, rust.pid], "paused": paused}), flush=True)
    finally:
        if paused and turn.poll() is None:
            turn.send_signal(signal.SIGCONT)


def get(instance, path):
    with contextlib.closing(http.client.HTTPConnection(LO, 18080, timeout=12)) as conn:
        conn.request("GET", path)
        with conn.getresponse() as response:
            require(response.status == 200 and json.load(response) == [instance, path],
                    "wrong Linux HTTP response")


def offline_request(path):
    with contextlib.closing(http.client.HTTPConnection(LO, 18080, timeout=10)) as conn:
        # Refusal of the Mac application listener itself is NOT the expected failure.
        conn.connect()
        try:
            conn.request("GET", path)
            conn.getresponse()
        except (ConnectionResetError, BrokenPipeError, http.client.RemoteDisconnected) as exc:
            return type(exc).__name__
        raise AssertionError("offline request received an HTTP response")


def interrupted(response):
    try:
        response.read()
    except http.client.IncompleteRead as exc:
        require(exc.partial == b"", "unexpected payload after relay stopped")
        return type(exc).__name__
    except ConnectionResetError as exc:
        return type(exc).__name__
    raise AssertionError("truncated response reported as complete")


def empty(snap):
    return not any(snap["streams"][k] for k in ("active", "connecting", "draining"))


def connected(snap):
    return (snap["session"] == "connected" and snap["identity"] == "authorized"
            and snap["signaling"] == "online" and snap["route"] == "relay")


def verify(instance, node, rust, cfg, rpc, env, mapping):
    def sample():
        running(node)
        running(rust)
        local = status(cfg)
        remote = rpc("sample")
        return local, remote

    def idle(count, initial=None):
        def check():
            left, right = sample()
            host = right["rust"]
            if not all(connected(s) and empty(s) for s in (left, host)):
                return False
            require(left["listeners"] == [f"{LO}:{mapping}"] and not host["listeners"], "wrong route")
            require(all(s["streams"]["opened"] == count for s in (left, host)), "stream count")
            fds = [mac_fds(node), mac_fds(rust), *right["fds"]]
            if initial and any(a > b for a, b in zip(fds, initial["fds"])):
                return False
            return {"generation": [left["generation"], host["generation"]],
                    "streams": [{k: s["streams"][k] for k in ("connecting", "active", "draining")}
                                for s in (left, host)],
                    "fds": fds, "pids": [node.pid, rust.pid, *right["pids"]],
                    "opened": count, "failed": [s["streams"]["failed"] for s in (left, host)]}
        return until(check, "stream drain and descriptor recovery", 15)

    def path(prefix):
        return f"/{prefix}/{secrets.token_hex(12)}"

    first, hold, gap, last = path("probe"), path("hold"), path("offline"), path("probe")
    get(instance, first)
    before = idle(1)
    require(before["failed"] == [0, 0], before)
    with contextlib.closing(http.client.HTTPConnection(LO, 18080, timeout=18)) as conn:
        conn.request("GET", hold)
        with conn.getresponse() as response:
            marker = PREFIX + hold.encode()
            require(response.status == 200 and response.read(len(marker)) == marker
                    and response.length == 1, "origin did not hold an incomplete response")
            left, right = sample()
            require(right["requests"] == [first, hold] and not right["ended"], "wrong in-flight path")
            require(all(s["streams"]["active"] == 1 for s in (left, right["rust"])), "inactive mapping")
            cut = time.monotonic()
            try:
                require(rpc("pause")["paused"], "TURN fault was not armed")
                failure = interrupted(response)
                interrupted_at = time.monotonic()

                def down():
                    local, remote = sample()
                    host = remote["rust"]
                    if (not remote["paused"] or remote["ended"] != [hold]
                            or local["session"] == "connected" or local["listeners"]
                            or not empty(local) or not empty(host)):
                        return None
                    require(all(s["streams"]["opened"] == 2 for s in (local, host)), "extra flow")
                    return [s["streams"]["failed"] for s in (local, host)]

                failed = until(down, "both sides release the interrupted stream")
                require(failed == [1, 1], f"expected only the held flow to fail: {failed}")
                blocked = offline_request(gap)
                require(rpc("sample")["requests"] == [first, hold], "gap reached Linux")
            finally:
                resumed = time.monotonic()
                require(not rpc("resume")["paused"], "TURN not resumed")

    def restored():
        l, r = sample()
        return (connected(l) and connected(r["rust"]) and
                l["generation"] > before["generation"][0] and
                r["rust"]["generation"] > before["generation"][1])

    until(restored, "new connected generation")
    get(instance, last)
    recovered = time.monotonic()
    after = idle(3, before)
    final = rpc("sample")
    require(before["pids"] == after["pids"], "process replacement during recovery")
    require(after["failed"] == failed, "additional failure while draining the recovered flow")
    require(final["requests"] == [first, hold, last] and final["ended"] == [hold],
            "request replay or bypass")
    return {"instance": instance, "mapping": mapping, "requests": final["requests"], "offline": gap,
            "interrupted_closed": final["ended"], "failed_at_outage": failed,
            "inflight_error": failure, "offline_error": blocked, "before": before, "after": after,
            "node": [subprocess.check_output([shutil.which("node"), "--version"],
                      env=env, cwd=cfg.parent, timeout=5, text=True).strip(), final["node"]],
            "interruption_s": round(interrupted_at - cut, 3),
            "pause_s": round(resumed - cut, 3), "resume_to_http_s": round(recovered - resumed, 3)}
