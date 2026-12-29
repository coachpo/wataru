"""Exercise uu-client and uu-host together against isolated services."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import contextlib
import hashlib
import json
import os
from pathlib import Path
import socket
from statistics import median
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from direct import LO, NAME, OTHER, TIMEOUT, decode_terminal_qr, require, wait_until
from lab import Client, Forward, Lab, Target, distant, everything, exactly, isolated, pattern, reset


def step(name, started=[time.monotonic()]):
    """Report how long the part that just ended took."""
    now = time.monotonic()
    print(f"  {name}: {now - started[0]:.1f}s", flush=True)
    started[0] = now


def sign_in(lab, stack):
    """Machine interface, QR login, authorization changes and exclusive use."""
    version = subprocess.check_output([lab.client_binary, "version", "--json"], text=True)
    version = json.loads(version)["data"]
    require(version["name"] == "uu-client" and version["control"] == 1, version)
    require(version["application"] == "loopback", "a test build must say so")
    require(lab.result("status") == {"role": "client", "session": "stopped", "identity": "login_required"},
            "initial status")
    target = Target().start(stack)
    client = Client(lab, "--device", "host", "--target", f"{LO}:{target.port}")
    state = client.wait(lambda s: s["session"] == "waiting_login", "login prompt")
    require(state["outside"] == [LO], "missing issuer bootstrap hint")
    require(state["identity"] == "login_required" and state["listen"].startswith(LO + ":"), state)
    client.refused("early")

    # A challenge belongs to the caller, not to a file or a later reader.
    kept = lab.root / "kept"
    with kept.open("wb") as file, subprocess.Popen(lab.client("login"), env=lab.bare, stdin=subprocess.PIPE,
                                                   stdout=file, stderr=subprocess.DEVNULL) as refused:
        code = refused.wait(5)  # Its stdin stays open, so only the refusal can end it.
    require(code and json.loads(kept.read_text())["code"] == "invalid_config", "QR written to a file")
    abandoned = subprocess.Popen(lab.client("login"), env=lab.bare, stdin=subprocess.PIPE,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    require(json.loads(abandoned.stdout.readline())["event"] == "qr", "no code to cancel")
    busy, code = lab.command("login")
    require(code and busy[-1]["code"] == "login_busy", busy)
    output, _ = abandoned.communicate(timeout=5)
    require(json.loads(output.splitlines()[-1])["code"] == "cancelled", output)
    require(lab.result("status")["identity"] == "login_required", "a cancelled login left an account")

    events = lab.sign_in()
    kinds = [e["event"] if e["event"] != "progress" else e["state"] for e in events]
    require(kinds == ["qr", "scanned", "confirmed", "result"], kinds)
    code = events[0]
    require(len(code["modules"]) == code["width"] ** 2, "malformed QR")
    if lab.accounts.decode_qr:
        # The same modules, as the terminal would show them.
        edge, half = code["width"] + 4, {"00": "█", "01": "▀", "10": "▄", "11": " "}
        light = [["0"] * edge for _ in range(edge + 1)]
        for i, module in enumerate(code["modules"]):
            light[i // code["width"] + 2][i % code["width"] + 2] = module
        rows = ["".join(half[a + b] for a, b in zip(light[y], light[y + 1])) for y in range(0, edge, 2)]
        decode_terminal_qr(rows, "https://qr.invalid/" + lab.accounts.last_ticket)
    account = lab.directory / "client.account.json"
    require(account.stat().st_mode & 0o777 == 0o600, "account permissions")

    # The running client picks the login up. The host is still offline.
    state = client.failed("device_offline")
    require(state["identity"] == "authorized" and state["device_online"] is False, state)
    require(lab.result("devices")["devices"] == [{"id": "host", "name": NAME, "online": False}, OTHER], "devices")
    # It might only be between two rooms, so connections wait for a few attempts.
    client.wait(lambda s: s["retry_at"] and s["retry_at"] / 1000 - time.time() > 3, "a device that stays offline")
    client.refused("offline")
    lab.start_host()
    state = client.connected()
    require(state["route"] == lab.route and state["generation"] == 1 and not state["error"], state)
    require(lab.result("devices")["devices"][0]["online"], "the host is online")
    with client.dial("echo first 5") as connection:
        connection.sendall(b"hello")
        require(exactly(connection, 5) == b"hello", "echo")
    status = lab.result("status")
    require(status["generation"] == 1, "status of the running client")
    require(state["outside"] == [LO] and "outside" not in status, "private route hint in public status")
    refused = Client(lab, "--device", "host")
    require(refused.process.wait(8) and refused.fault["code"] == "already_running", refused.fault)

    # Revocation stops the session and keeps connections from waiting.
    held = client.dial("hold revoked")
    require(exactly(held, 5) == b"held\n", "held stream")
    lab.accounts.expired.add("client")
    lab.rooms.tell("client", "expired", {})
    state = client.wait(lambda s: s["session"] == "waiting_login", "revocation")
    require(state["identity"] == "expired" and state["error"]["code"] == "login_required", state)
    reset(held)
    client.refused("revoked")
    events, code = lab.command("devices")
    require(code and events[-1]["code"] == "login_required", events)
    lab.accounts.expired.clear()
    lab.sign_in()
    # The saved login counts, even before the running client has noticed it.
    require(lab.result("status")["identity"] == "authorized", "a stale login in the status")
    client.connected(1)

    # Another login replaces the one in use. Connections wait for its session,
    # and nothing claims that the old one goes on.
    held = client.dial("hold replaced")
    require(exactly(held, 5) == b"held\n", "held stream")
    seen = len(client.states)
    lab.sign_in()
    reset(held)
    with client.dial("echo replacement 5") as connection:
        connection.sendall(b"again")
        require(exactly(connection, 5) == b"again", "a connection after another login")
    between = [(s["session"], (s["error"] or {}).get("code")) for s in client.states[seen:]
               if s["generation"] == 2 and s["route"] == "unknown"]
    require(between and all(session == "reconnecting" and code != "login_required" for session, code in between),
            between)
    # This account cannot see the device. The next one can, and is used at once.
    lab.accounts.listed = False
    lab.sign_in()
    require(client.failed("device_missing")["session"] == "reconnecting", client.state)
    client.wait(lambda s: s["retry_at"] and s["retry_at"] / 1000 - time.time() > 6, "a longer pause")
    lab.accounts.listed = True
    lab.sign_in()
    started = time.monotonic()
    client.connected(3)
    require(time.monotonic() - started < 5, "a new login waited for the next attempt")
    # A login shows in the account's device list once, whatever happens later.
    require(lab.accounts.count[lab.accounts.registration_op] == 2, "the client registered again")
    require(lab.result("logout") == {"state": "login_required"}, "logout")
    client.wait(lambda s: s["session"] == "waiting_login" and s["identity"] == "login_required", "logout")
    lab.sign_in()
    client.connected(4)
    client.finish()
    require(lab.result("status") == {"role": "client", "session": "stopped", "identity": "authorized"},
            "authorization after a restart")
    require([r.split()[1] for r in target.requests] == ["first", "revoked", "replaced", "replacement"],
            target.requests)
    secrets = [t for token in lab.accounts.tokens.values() for t in token] + ["qr.invalid"]
    for log in lab.root.glob("client-*.log"):
        require(not any(secret in log.read_text() for secret in secrets), "account material in a log")


def negotiation(lab, stack):
    """A stalled upload must not block other streams on the same connection."""
    lab.start_host()
    lab.sign_in()
    target = Target().start(stack)
    client = Client(lab, "--device", "host", "--target", f"{LO}:{target.port}")
    session = client.connected()
    with client.dial("echo negotiation 5") as stream:
        stream.sendall(b"first")
        require(everything(stream) == b"first", "SYN with a capability offer failed")
    client.idle()
    streams = client.current()["streams"]
    require(streams["opened"] == streams["credited"] == 1, streams)
    require(target.requests == ["echo negotiation 5"], "repeated negotiation request")

    data = pattern(24 << 20, 17)
    with client.dial(f"gated backlog {len(data)}") as held, ThreadPoolExecutor(1) as pool:
        sending = pool.submit(held.sendall, data)
        try:
            wait_until(lambda: lab.host_status()["streams"]["bytes_received"] >= 4 << 20,
                       "the initial upload window to reach the blocked target")
            with client.dial("echo independent 5") as stream:
                stream.sendall(b"other")
                require(everything(stream) == b"other", "one upload blocked the entire mapping")
            require(not sending.done() and lab.host_status()["streams"]["failed"] == 0,
                    "the stopped target did not apply backpressure")
        finally:
            target.release.set()
        sending.result(timeout=TIMEOUT)
        require(everything(held) == b"25165824\n", "incomplete gated upload")
        require(target.received["backlog"] == (len(data), hashlib.sha256(data).hexdigest()), "upload mismatch")
    client.idle()
    final = client.current()
    require(final["generation"] == session["generation"], "a blocked write caused a new session")
    for stats in (final["streams"], lab.host_status()["streams"]):
        require(stats["opened"] == stats["credited"] == 3 and not stats["failed"], stats)
        require(not stats["unconfirmed_bytes"], stats)
    client.finish()


def traffic(lab, stack):
    """Concurrent, large, slow, half-closed and refused connections."""
    lab.start_host()
    lab.sign_in()
    target = Target().start(stack)
    client = Client(lab, "--device", "host", "--target", f"{LO}:{target.port}")
    # Accepted before there is a session, served by the first one.
    early = client.dial("echo early 5")
    early.sendall(b"early")
    state = client.connected()
    require(state["route"] == lab.route, state)
    require(exactly(early, 5) == b"early", "early connection")
    early.close()
    client.idle()
    step("early connection")
    before = client.fds()
    failures = []

    def guarded(function, *arguments):
        def run():
            try:
                function(*arguments)
            except Exception as error:  # Reported by the main thread
                failures.append(f"{arguments}: {error!r}")
        thread = threading.Thread(target=run)
        thread.start()
        return thread

    def both_ways(seed, size):
        data = pattern(size, seed)
        with client.dial(f"echo duplex{seed} {size}") as connection:
            sender = guarded(connection.sendall, data)
            require(exactly(connection, size) == data, "corrupted echo")
            sender.join()

    started = time.monotonic()
    threads = [guarded(both_ways, seed, 4 << 20) for seed in range(8)]
    for thread in threads:
        thread.join()
    require(not failures, failures[:3])
    rate = 64 / (time.monotonic() - started)
    step("duplex")

    # The application ends its side first and still gets the whole response.
    with client.dial("send half 6291456 5") as connection:
        connection.shutdown(socket.SHUT_WR)
        require(everything(connection) == pattern(6 << 20, 5), "truncated response")
    step("half close")
    # A reader far slower than the network, longer than any fixed grace.
    size = 24 << 20
    with client.dial(f"send slow {size} 6") as connection:
        data = bytearray()
        while block := connection.recv(1 << 20):
            data += block
            time.sleep(0.12)
        require(bytes(data) == pattern(size, 6), "truncated slow response")
    step("slow reader")
    with client.dial("sink upload 25165824 0") as connection:
        payload = pattern(24 << 20, 7)
        connection.sendall(payload)
        reply = everything(connection)
        if reply != b"25165824\n":
            raise AssertionError(f"upload: reply={reply!r}, target={target.received.get('upload')}, "
                                 f"viewer={client.current()['streams']}, host={lab.host_status()['streams']}")
        require(target.received.get("upload") == (len(payload), hashlib.sha256(payload).hexdigest()),
                "upload contents")
    step("upload")
    client.idle()
    require(client.state["streams"]["failed"] == 0, client.state)

    # Many short connections at once, then none left behind.
    def short(index):
        with client.dial(f"echo short{index} 1000") as connection:
            connection.sendall(b"x" * 1000)
            require(exactly(connection, 1000) == b"x" * 1000, "short echo")
    for _ in range(3):
        threads = [guarded(short, index) for index in range(100)]
        for thread in threads:
            thread.join()
    require(not failures, failures[:3])
    step("short connections")

    # A stopped service behind the host fails its own connections only.
    held = client.dial("hold other")
    require(exactly(held, 5) == b"held\n", "held stream")
    port = target.port
    target.halt()
    reset(client.dial("echo refused 1"))
    require(client.wait(lambda s: s["target_state"] == "refused", "refusal")["session"] == "connected",
            "a refusal ended the session")
    target.release.set()
    require(everything(held) == b"released\n", "another stream was affected")
    again = Target(port).start(stack)
    with client.dial("echo again 5") as connection:
        connection.sendall(b"again")
        require(exactly(connection, 5) == b"again", "target after a restart")
    require(client.wait(lambda s: s["target_state"] == "accepted", "recovery") and again.requests == ["echo again 5"],
            again.requests)
    held.close()
    client.idle()
    wait_until(lambda: client.fds() <= before, f"descriptors: {client.fds()} > {before}")
    wait_until(lambda: lab.host_status()["streams"]["active"] == 0, "streams on the host")
    print(json.dumps({"route": state["route"], "duplex_mib_s": round(rate, 1), "peak_mib": client.memory()}))
    client.finish()


def faults(lab, stack):
    """Lost peers and signaling, an unwilling host, recovery and an orderly stop."""
    lab.start_host()
    lab.sign_in()
    target = Target().start(stack)
    client = Client(lab, "--device", "host", "--target", f"{LO}:{target.port}")
    client.connected()

    def held(name):
        connection = client.dial("hold " + name)
        require(exactly(connection, 5) == b"held\n", "held stream")
        return connection

    def works(name):
        with client.dial(f"echo {name} 5") as connection:
            connection.sendall(b"works")
            require(exactly(connection, 5) == b"works", "echo")

    # The host dies. Its streams fail, later connections wait for the next room.
    victim = held("killed")
    lab.kill_host()
    reset(victim)
    require(client.current()["session"] == "reconnecting", "a stream was reset before the state said why")
    client.wait(lambda s: s["session"] == "reconnecting" and s["error"]["code"] in
                ("session_lost", "device_offline", "device_unavailable"), "loss of the host")
    waiting = client.dial("echo waited 6")
    waiting.sendall(b"waited")
    lab.start_host()
    require(exactly(waiting, 6) == b"waited", "a connection made during the outage")
    waiting.close()
    generation = client.connected(1)["generation"]

    # Losing only the room connection affects no stream.
    survivor = held("survivor")
    lab.rooms.quiet = True
    lab.rooms.cut("client")
    works("unsignaled")
    require(client.state["generation"] == generation, "the data session was replaced")
    # The host without its room refuses new streams until the old session ends,
    # which a busy one would not do for minutes.
    upload = client.dial("sink upload 1073741824 0")

    def push():
        with contextlib.suppress(OSError):
            while True:
                upload.sendall(pattern(1 << 18))
    threading.Thread(target=push, daemon=True).start()
    wait_until(lambda: "sink upload 1073741824 0" in target.requests, "an upload under way")
    rooms = lab.rooms.generation
    lab.rooms.cut("host")
    wait_until(lambda: lab.host_status()["signaling"] == "offline", "host without signaling")
    moved = client.dial("echo moved 5")
    moved.sendall(b"works")
    reset(survivor)
    require(client.current()["session"] != "connected", "a stream was reset before the state said why")
    require(exactly(moved, 5) == b"works", "a connection from before the replacement")
    moved.close()
    require(client.state["generation"] == generation + 1 and lab.rooms.generation > rooms, client.state)
    lab.rooms.quiet = False

    # An account that lost the device, then a host that turns the client down.
    lab.accounts.listed = False
    lab.kill_host()
    client.failed("device_missing")
    client.refused("missing")
    lab.accounts.listed = True
    lab.rooms.refusal = 2100
    lab.start_host()
    client.failed("device_unavailable")
    lab.rooms.refusal = None
    lab.rooms.silent = True
    requests = lab.rooms.requests
    wait_until(lambda: lab.rooms.requests > requests, "another attempt")
    client.wait(lambda s: s["error"] and "did not answer" in s["error"]["message"], "a silent host")
    lab.rooms.silent = False
    generation = client.connected(generation + 1)["generation"]
    works("recovered")

    # The host opens its room again at once after an orderly end.
    rooms = lab.rooms.generation
    elapsed = client.finish()
    started = time.monotonic()
    lab.published(rooms)
    require(elapsed < 3 and time.monotonic() - started < 3, "the end of the session looked like a failure")
    require(not list(lab.directory.glob("*.status.*")), "status resources left behind")
    with contextlib.closing(socket.socket()) as probe:
        port = int(client.state["listen"].rpartition(":")[2])
        require(probe.connect_ex((LO, port)) != 0, "the listener survived")
    seen = [r.split()[1] for r in target.requests]
    require(seen == ["killed", "waited", "survivor", "unsignaled", "upload", "moved", "recovered"],
            f"repeated or unexpected requests: {seen}")


def detour(ice, through):
    """Route one peer through a different path to the same TURN server."""
    (server,) = ice["iceServers"]
    (url,) = server["urls"]
    scheme, host, rest = url.split(":", 2)
    port, _, query = rest.partition("?")
    urls = [f"{scheme}:%s:%d?{query}" % through((host, int(port)))]
    return {**ice, "iceServers": [{**server, "urls": urls}]}


def far(lab, stack, *, host_rtt_ms=None):
    """A TURN server further away than one connectivity check may take."""
    if host_rtt_ms is None:
        lab.rooms.viewer_ice = detour(lab.rooms.viewer_ice, lambda server: distant(stack, server, 0.075))
    else:
        lab.rooms.ice = detour(lab.rooms.ice, lambda server: distant(stack, server, host_rtt_ms / 2000))
    lab.start_host()
    lab.sign_in()
    target = Target().start(stack)
    client = Client(lab, "--device", "host", "--target", f"{LO}:{target.port}")
    require(client.connected()["route"] == "relay", client.state)
    require(lab.rooms.requests == 1, "the first attempt failed")
    with client.dial("send far 1048576 1") as connection:
        require(everything(connection) == pattern(1 << 20, 1), "response")
    client.finish()


def frozen(lab, stack):
    """A network that goes away while a relay over TCP is stuck in a write."""
    require(sys.platform == "linux", "only Linux can limit the send buffers of a test")
    largest = Path("/proc/sys/net/ipv4/tcp_wmem").read_text().split()[2]
    require(int(largest) <= 65536, "limit send buffers: docker run --sysctl net.ipv4.tcp_wmem='4096 16384 65536'")
    path = Forward().start(stack)
    lab.rooms.viewer_ice = detour(lab.rooms.viewer_ice, path.to)
    lab.start_host()
    lab.sign_in()
    target = Target().start(stack)
    client = Client(lab, "--device", "host", "--target", f"{LO}:{target.port}")
    require(client.connected()["route"] == "relay", client.state)
    upload = client.dial("sink upload 1073741824 0")

    def push():
        with contextlib.suppress(OSError):
            while True:
                upload.sendall(pattern(1 << 20))
    threading.Thread(target=push, daemon=True).start()
    wait_until(lambda: client.current()["streams"]["bytes_sent"] > 4 << 20, "an upload under way")
    path.freeze()
    client.wait(lambda s: s["session"] == "reconnecting", "loss of the network")
    client.connected(1)
    with client.dial("echo recovered 5") as connection:
        connection.sendall(b"works")
        require(exactly(connection, 5) == b"works", "echo")
    client.finish()


def expiry(lab, stack):
    """Local expiration of a synthetic token, without a revocation message."""
    lab.start_host()
    lab.accounts.token_lifetime = 10
    lab.sign_in()
    target = Target().start(stack)
    stack.callback(target.release.set)
    client = Client(lab, "--device", "host", "--target", f"{LO}:{target.port}")
    session = client.connected()
    with client.dial("hold expiring") as held:
        require(exactly(held, 5) == b"held\n", "no active stream before expiry")
        before = lab.accounts.count["login/by_qrcode"]
        client.wait(lambda s: s["session"] == "waiting_login" and s["identity"] == "expired", "local expiry")
        reset(held)
        require(lab.accounts.count["login/by_qrcode"] == before, "automatic re-login")
    lab.accounts.token_lifetime = 600
    lab.sign_in()
    client.connected(session["generation"])
    with client.dial("echo authorized 5") as stream:
        stream.sendall(b"works")
        require(everything(stream) == b"works", "new authorization not applied")
    require(target.requests == ["hold expiring", "echo authorized 5"], "replayed stream")
    client.finish()


def process_sample(process):
    root = Path("/proc") / str(process.pid)
    stats = (root / "stat").read_text().rsplit(") ", 1)[1].split()
    ticks = int(stats[11]) + int(stats[12])  # utime and stime
    status = (root / "status").read_text()
    return {"fd": len(os.listdir(root / "fd")), "cpu_ms": round(ticks * 1000 / os.sysconf("SC_CLK_TCK")),
            "rss_kib": int(status.split("VmRSS:")[1].split()[0]),
            "peak_kib": int(status.split("VmHWM:")[1].split()[0])}


def soak(lab, stack, seconds):
    """Keep one stream active during the entire series of short connections."""
    # Expiry must terminate a session (tested separately). The two synthetic
    # identities for a steady-state measurement must outlive the workload.
    lab.accounts.token_lifetime = seconds + 4 * TIMEOUT
    lab.start_host()
    lab.sign_in()
    target = Target().start(stack)
    client = Client(lab, "--device", "host", "--target", f"{LO}:{target.port}")
    session = client.connected()
    require(session["route"] == lab.route, session)
    samples, received = [], 0
    started = time.monotonic()
    with client.dial(f"echo steady {64 * seconds + 1}") as persistent:
        for i in range(seconds):
            probe = os.urandom(64)
            before = time.monotonic()
            persistent.sendall(probe)
            require(exactly(persistent, len(probe)) == probe, "persistent echo mismatch")
            samples.append(1000 * (time.monotonic() - before))
            bulk = i % 30 == 0
            data = os.urandom(1 << 20 if bulk else 4096)
            before = time.monotonic()
            with client.dial(f"echo short-{i} {len(data)}") as other:
                other.sendall(data)
                require(everything(other) == data, "short echo mismatch")
            elapsed = time.monotonic() - before
            received += len(probe) + len(data)
            if bulk or i == seconds - 1:
                def steady():
                    state = client.current()
                    require(state["generation"] == session["generation"], "session changed")
                    return state["streams"]["active"] == 1 and not state["streams"]["draining"]

                wait_until(steady, "only the persistent connection left")
                print(json.dumps({"step": i + 1, "wall_s": round(time.monotonic() - started, 3),
                                  "route": lab.route, "client": process_sample(client.process),
                                  "host": process_sample(lab.host), "echo_bytes": received,
                                  "bulk_mib_s": round(2 / elapsed, 2) if bulk else None}), flush=True)
            time.sleep(max(0, started + i + 1 - time.monotonic()))
        persistent.sendall(b".")
        require(everything(persistent) == b".", "the persistent stream lost its tail")
    client.idle()
    expected = ["steady"] + [f"short-{i}" for i in range(seconds)]
    require([line.split()[1] for line in target.requests] == expected, "repeated or missing request")
    for stats in (client.current()["streams"], lab.host_status()["streams"]):
        require(stats["opened"] == seconds + 1 and stats["failed"] == 0, stats)
    client.finish()
    print(json.dumps({"messages": seconds, "bytes_each_way": received + 1,
                      "median_rtt_ms": round(median(samples), 3),
                      "p95_rtt_ms": round(sorted(samples)[(95 * seconds - 1) // 100], 3)}))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    groups = {"login": sign_in, "expiry": expiry, "traffic": traffic, "faults": faults, "far": far, "frozen": frozen,
              "credit": negotiation,
              "far-host-150": lambda lab, stack: far(lab, stack, host_rtt_ms=150),
              "far-host-300": lambda lab, stack: far(lab, stack, host_rtt_ms=300)}
    parser.add_argument("group", choices=[*groups, "soak"])
    parser.add_argument("--host", type=Path, required=True, help="uu-host to interoperate with")
    parser.add_argument("--client", type=Path, required=True)
    parser.add_argument("--relay", type=Path, help="relay-fixture, for every route except direct")
    parser.add_argument("--route", choices=["direct", "udp", "tcp", "tls"], default="direct")
    parser.add_argument("--decode-qr", action="store_true")
    parser.add_argument("--seconds", type=int, help="length of the Linux soak workload (default: 1800)")
    args = parser.parse_args()
    if args.seconds is not None and (args.group != "soak" or args.seconds <= 0):
        parser.error("--seconds is a positive integer only for soak")
    if args.group == "soak" and sys.platform != "linux":
        parser.error("soak requires Linux process accounting")
    isolated()
    with tempfile.TemporaryDirectory(prefix="uu-") as work, contextlib.ExitStack() as stack:
        lab = Lab(stack, Path(work), args.host, args.client, args.relay, args.route, args.decode_qr)
        started = time.monotonic()
        if args.group == "soak":
            soak(lab, stack, args.seconds or 1800)
        else:
            groups[args.group](lab, stack)
        require(not lab.accounts.errors and not lab.rooms.errors,
                f"service: {lab.accounts.errors} {lab.rooms.errors}")
        host = subprocess.check_output([args.host, "version"], text=True).strip()
        print(f"PASS {args.group} {args.route} with {host} in {time.monotonic() - started:.1f}s")


if __name__ == "__main__":
    main()
