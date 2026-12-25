"""Both real transport adapters in one supervisor. Synthetic account, WSS edge and packetFlow."""
import argparse
import contextlib
import importlib.util
import json
import os
from pathlib import Path
import secrets
import socket
import sys
import tempfile
import threading

sys.path.insert(0, str(Path(__file__).resolve().parent))
from direct import LO, require, wait_until
from four_process import Joint, REPOSITORY, Site, fetch, owns_connection, socks
from lab import isolated, reset
from bridge import Channel, covers
from edge import Edge


# Resolves to ::1 in a Debian container without being one of the names the policy keeps local.
SITE_V6 = "ip6-localhost"


def cf(state):
    return next(route for route in state["metrics"]["routes"] if route["id"] == "cf")


def helpers(profile):
    """Only these two binaries in the lab's own PID namespace."""
    uu, cf_route = profile["routes"]
    paths = {uu["uu"]["helper"], cf_route["cloudflare"]["helper"]}
    running = set()
    for pid in Path("/proc").iterdir():
        if pid.name.isdigit():
            with contextlib.suppress(FileNotFoundError):
                if os.readlink(pid / "exe") in paths:
                    running.add(pid.name)
    return running


def start(joint, profile, **settings):
    first = joint.start(**profile, **settings)
    joint.connected()
    joint.until(lambda state: cf(state).get("healthy"), "authenticated exit through cloudflared")
    return first


def unchanged(first, state):
    require(all(state[k] == first[k] for k in ("runID", "childPID", "boundPort")), "the local entry restarted")
    require("outside" not in state.get("transport", {}) and "outside" not in cf(state), "route hints in UI")


def manual(joint, edge, profile, primary, backup):
    site = joint.stack.enter_context(Site("::1"))
    threading.Thread(target=site.serve_forever, daemon=True).start()
    joint.stack.callback(site.shutdown)
    joint.stack.callback(site.release.set)
    web = site.server_address[1]
    name = SITE_V6
    first = start(joint, profile, capture={"mode": "manual"}, policy={"mode": "smart", "rules": [
        {"id": "proxy", "type": "domain", "value": name, "action": "proxy"},
    ]})
    processes = helpers(profile)
    require(len(processes) == 2, "both managed components must be running")
    expected = []

    def request(label, route, hold=False):
        path = ("/hold/" if hold else "/") + label
        expected.append(path)
        conn = socks(first["boundPort"], name, web)
        state = joint.until(lambda s: s["metrics"]["tunnels"], "route decision")
        unchanged(first, state)
        row, = state["metrics"]["tunnels"]
        require(row["action"] == "proxy" and row["routeID"] == route and row["endpointID"] == "exit"
                and row["ruleID"] == "proxy", row)
        owner = primary if route == "uu" else backup
        require(owns_connection(owner.pid, web), f"actual socket did not follow {route}")
        if hold:
            conn.sendall(f"GET {path} HTTP/1.1\r\nHost: site\r\n\r\n".encode())
            response = b""
            while path.encode() not in response:
                block = conn.recv(4096)
                require(block, "no response prefix")
                response += block
            return conn
        with conn:
            require(fetch(conn, path) == (200, path.encode()), label)
        joint.until(lambda s: not s["metrics"]["tunnels"], "request to drain")

    def denied():
        try:
            unexpected = socks(first["boundPort"], name, web)
        except ConnectionRefusedError:
            return
        unexpected.close()
        raise AssertionError("an unavailable or locked route silently fell back")

    with request("from-uu", "uu", hold=True) as held:
        joint.lab.kill_host()
        reset(held)
    joint.until(lambda s: s["transport"]["session"] == "reconnecting" and not s["metrics"]["tunnels"], "UU loss")
    request("to-cf", "cf")
    joint.lab.start_host()
    joint.connected(1)
    request("preferred-uu", "uu")
    joint.console.call("networkChanged", expected=joint.snapshot(), networkID="ethernet/test")
    with request("from-cf", "cf", hold=True) as held:
        edge.stop()
        reset(held)
    # Keep cloudflared running: a listening port is not a healthy route.
    joint.until(lambda s: cf(s)["state"] == "ready" and cf(s).get("healthy") is False
                and not s["metrics"]["tunnels"], "WSS loss with the helper still listening")
    request("to-uu", "uu")
    joint.lab.kill_host()
    joint.until(lambda s: s["transport"]["session"] == "reconnecting", "both routes lost")
    denied()
    edge.start()
    joint.until(lambda s: cf(s).get("healthy"), "WSS authentication recovered")
    request("preferred-cf", "cf")
    joint.console.call("networkChanged", expected=joint.snapshot(), networkID="locked/test")
    denied()
    joint.lab.start_host()
    joint.connected(2)
    request("locked-uu", "uu")
    require(helpers(profile) == processes, "a network outage restarted a managed component")
    joint.halt()
    wait_until(lambda: not helpers(profile), "both manual transport processes to end")
    require(site.seen == expected, f"replayed or missing requests: {site.seen}")
    print("verified TCP route order, switches and no replay:", site.seen, flush=True)


def tunnel(joint, edge, profile, primary, backup):
    spec = importlib.util.spec_from_file_location("echo", REPOSITORY / "tests/network/linux-echo.py")
    echo = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(echo)
    first = start(joint, profile, capture={"mode": "tun", "mtu": 1500, "dnsProxy": True},
                  policy={"mode": "smart", "rules": []})
    interface = Path("/sys/class/net/twinferry0")

    def owns_tun(server):
        # The kernel lists a child under the thread that started it.
        lists = [task.joinpath("children").read_text() for task in Path(f"/proc/{server.pid}/task").iterdir()]
        for pid in " ".join(lists).split():
            with contextlib.suppress(FileNotFoundError):
                command = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0", 1)[0]
                if command == os.fsencode(joint.tun_helper.resolve()):
                    return True
        return False

    def exchange(session, route):
        for version, size in ((4, 1252), (6, 1232)):
            payload = secrets.token_bytes(size)
            session.send(echo.request(version, payload))
            echo.verify(session.receive(), version, payload)
        state = joint.snapshot()
        unchanged(first, state)
        row, = state["metrics"]["tunnels"]
        require(row["protocol"] == "IP" and row["action"] == "proxy" and row["routeID"] == route, row)
        require(owns_tun(primary if route == "uu" else backup), "TUN is not owned by the reported exit")
        require(interface.exists() and row["upBytes"] >= 2560 and row["downBytes"] >= 2560, "IP path not active")

    def enter(route):
        session = Channel(first["bridge"], "ip")
        plan = session.reply
        require(plan["mtu"] == 1280 and plan["includedRoutes"] == ["0.0.0.0/0", "::/0"], plan)
        require(plan["dnsServers"] == [], "an independent DNS provider was selected")
        require(all(covers(plan["excludedRoutes"], own) for own in (LO, "::1")), "the outer route is not excluded")
        require(not covers(plan["excludedRoutes"], "8.8.8.8"), plan["excludedRoutes"])
        exchange(session, route)
        print("verified IP via", route, "excluded prefixes", len(plan["excludedRoutes"]), flush=True)
        return session

    def released():
        wait_until(lambda: not interface.exists(), "exclusive Linux TUN to close")
        wait_until(lambda: not owns_tun(primary) and not owns_tun(backup), "the previous TUN helper to exit")
        joint.until(lambda s: not s["metrics"]["tunnels"], "IP session to drain")

    session = enter("uu")
    joint.lab.kill_host()
    session.ended()
    released()
    session = enter("cf")
    joint.lab.start_host()
    joint.connected(1)
    exchange(session, "cf")  # Recovery is for new sessions. Do not silently migrate this one.
    edge.stop()
    session.ended()
    released()
    session = enter("uu")
    joint.console.call("networkChanged", expected=joint.snapshot(), networkID="wifi/new")
    exchange(session, "uu")
    session.finish()
    released()
    state = joint.snapshot()
    require(state["metrics"]["networkID"] == "wifi/new", "missing network revision")
    for key in ("token", "certificate"):
        require(first["bridge"][key] not in json.dumps(state["events"]), f"bridge {key} in the journal")
    for key in ("proxyUpBytes", "proxyDownBytes"):
        require(state["metrics"][key] == 12800, f"incorrect {key}: {state['metrics'][key]}")
    joint.halt()
    wait_until(lambda: not helpers(profile), "both IP transport processes to end")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("host", "client", "core", "relay", "cloudflared", "tun-helper", "edge-certificate", "edge-key"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--route", choices=["direct", "udp", "tcp", "tls"], default="direct")
    parser.set_defaults(quic=False, peer=None)
    args = parser.parse_args()
    require(sys.platform == "linux" and Path("/.dockerenv").exists(), "use an isolated Linux Docker container")
    isolated()
    hostname = "edge.twinferry.test"
    require(socket.gethostbyname(hostname) == LO, "use the isolated edge fixture")
    with tempfile.TemporaryDirectory(prefix="dual-") as work, contextlib.ExitStack() as stack:
        joint = Joint(stack, Path(work), args)
        options = ["--udp", "1", "--tun-helper", args.tun_helper.resolve(strict=True)]
        primary = joint.start_exit(*options)
        with socket.create_server((LO, 0)) as spare:
            port = spare.getsockname()[1]
        backup = joint.start_exit(*options, port=port)
        edge = Edge(args.edge_certificate, args.edge_key, port, hostname)
        stack.callback(edge.stop)
        edge.start()
        joint.lab.start_host()
        joint.sign_in()
        config = joint.config()
        identity = {k: config[k] for k in ("serverName", "tokenFile", "caFile")}
        cloudflare = dict(helper=str(args.cloudflared.resolve(strict=True)), hostname=hostname,
                          stateDir=str(joint.state / "access"))
        access = dict(id="cf", kind="cloudflare", endpointID="exit", cloudflare=cloudflare, **identity)
        profile = dict(routes=[*config["routes"], access], routePolicy="preferUU",
                       networkID="wifi/test", routePolicies={"ethernet": "preferCloudflare", "locked": "locked"},
                       connectTimeoutMs=5000)
        manual(joint, edge, profile, primary, backup)
        tunnel(joint, edge, profile, primary, backup)
        require(edge.upgrades, "cloudflared never reached the edge")
        wait_until(lambda: not edge.active, "WSS connections to close")
        require(not joint.lab.accounts.errors and not joint.lab.rooms.errors, "offline control error")
        print("PASS dual", args.route, "with", edge.upgrades, "local WSS upgrades")


if __name__ == "__main__":
    main()
