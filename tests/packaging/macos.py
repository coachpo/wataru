"""只从已移到独立目录的应用启动组件，不加载仓库里的程序，也不依赖开发机的 PATH。由 macos.sh 调用。"""

import base64
from contextlib import contextmanager
import http.client
import http.server
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import threading
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "support"))
from console import Console

HOST = "127.0.0.1"
POLICY = {"mode": "smart", "defaultAction": "proxy", "unknownAction": "auto", "rules": []}
CORE = Path(sys.argv[1])
STATE = Path(os.environ["TUNNEL_STATE_DIR"])


def call(action, **fields):
    """每个指令使用全新的适配器，模拟界面退出后重新认领后台。"""
    with Console(CORE, STATE, env=dict(os.environ), timeout=20) as console:
        return console.call(action, **fields)


class Target(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        self.visits = []
        super().__init__((HOST, 0), Page)


class Page(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.server.visits.append(self.path)
        self.send_response(200)
        self.send_header("Content-Length", "18")
        self.end_headers()
        self.wfile.write(b"TwinFerry-package\n")


def fetch(port, path):
    connection = http.client.HTTPConnection(HOST, port, timeout=8)
    try:
        connection.request("GET", path)
        response = connection.getresponse()
        assert (response.status, response.read()) == (200, b"TwinFerry-package\n")
    finally:
        connection.close()


@contextmanager
def exit_service(token):
    process = subprocess.Popen(
        [CORE, "server", "--host", HOST, "--port", "0", "--token-file", token,
         "--cert-file", Path("tls-server.pem").resolve(), "--key-file", Path("tls-server-key.pem").resolve()],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True,
    )
    try:
        for line in process.stdout:
            if "已监听" in line:
                yield int(line.split("已监听 ", 1)[1].split("（")[0].rpartition(":")[2])
                break
        else:
            raise AssertionError("出口未能监听")
        process.terminate()
        assert process.wait(10) == 0
    finally:
        process.kill()
        process.wait()


def probe_bridge(settings):
    """由独立的 Swift 进程经与扩展相同的 Network.framework 认证。内核拒绝过期令牌之后仍须可用。"""
    token = bytearray(base64.b64decode(settings["token"]))
    assert len(token) == 32
    token[0] ^= 1
    stale = {**settings, "token": base64.b64encode(token).decode()}
    for bridge, accepted in ((stale, False), (settings, True)):
        result = subprocess.run(["./peer", "--probe"], input=json.dumps(bridge) + "\n", text=True,
                                capture_output=True, timeout=15)
        assert (result.returncode == 0 and result.stdout == "OK\n") == accepted, result


def exercise(exit_port, target_port, token, scenario):
    fixed = scenario in ("fixed", "denied")
    identity = {"endpointID": "test-exit", "serverName": "localhost",
                "caFile": str(Path("tls-ca.pem").resolve()), "tokenFile": str(token)}
    route = {"id": "tcp", "kind": "tcp", **identity, "dialHost": HOST, "dialPort": exit_port}
    config = {
        **identity, "listenHost": HOST, "listenPort": 0, "selectedRouteID": route["id"], "routes": [route],
        "routePolicy": "locked", "routePolicies": {}, "policy": POLICY,
        "capture": {"mode": "transparent" if scenario == "bridge" else "manual", "dnsProxy": False, "mtu": 1280},
        "networkID": f"other/{uuid.uuid4()}", "dnsServers": [], "bypass": [],
        "connectTimeoutMs": 5000, "heartbeatTimeoutMs": 10000, "stallTimeoutMs": 10000, "maxConnections": 16,
    }
    if fixed:
        config["fixedTarget"] = f"{HOST}:{target_port}"
    assert call("preflight", config=config)["selectedRouteID"] == route["id"]
    started = call("start", routeID=route["id"], configRevision=str(uuid.uuid4()), config=config)
    try:
        current = call("snapshot")
        assert current["state"] == "listening"
        assert all(current[key] == started[key] for key in ("supervisorID", "runID"))
        if scenario == "bridge":
            probe_bridge(current["bridge"])
            return
        assert "bridge" not in current
        path = "/fixed" if fixed else f"http://{HOST}:{target_port}/proxy"
        try:
            fetch(current["boundPort"], path)
        except (ConnectionError, http.client.RemoteDisconnected):
            assert scenario == "denied"
        else:
            assert scenario != "denied"
    finally:
        assert call("stop", expected=call("snapshot"))["state"] == "absent"
        assert not (STATE / "client.pid").exists()


def access_login():
    """外层登录由内置守卫看管，替身程序不得得到内核自己的运行参数。"""
    helper, state = Path("synthetic-access").resolve(), Path("access-state").resolve()
    helper.write_text('#!/bin/sh\nset -eu\n[ "$1" = access ] && [ "$2" = login ] || exit 2\n'
                      'env | cut -d= -f1 | sort > "$HOME/names"\n')
    helper.chmod(0o700)
    call("cloudflareLogin",
         cloudflare={"hostname": "offline.example.test", "helper": str(helper), "stateDir": str(state)})
    names = set((state / "names").read_text().split())
    assert not any(name.startswith(("TUNNEL_", "TWINFERRY_", "SIMPLE_TUNNEL_")) for name in names), names


def main():
    version = subprocess.check_output([CORE, "version"], text=True).strip()
    assert call("runtime")["version"] == version
    preview = call("policyPreview", policy=POLICY, host=HOST)
    assert preview["decision"]["action"] == "direct" and preview["version"]
    access_login()

    token = Path("client.token").resolve()
    token.write_text(secrets.token_urlsafe(32))
    target = Target()
    threading.Thread(target=target.serve_forever, daemon=True).start()
    port = target.server_address[1]
    with exit_service(token) as exit_port:
        for scenario in ("manual", "fixed", "bridge"):
            exercise(exit_port, port, token, scenario)
        # 回环固定目标属于出口。换成错误凭据时，不能绕过认证连到入口所在机器的同名服务。
        token.write_text(secrets.token_urlsafe(32))
        exercise(exit_port, port, token, "denied")
    target.shutdown()
    assert target.visits == [f"http://{HOST}:{port}/proxy", "/fixed"], target.visits
    print("独立应用中的桌面控制、后台重接、扩展桥认证、HTTP、固定 TCP 及停机回收通过")


if __name__ == "__main__":
    main()
