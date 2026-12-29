"""以控制台的方式驱动内核：经匿名管道与 `wataru-core desktop` 逐行交换 JSON。"""

import json
import queue
import subprocess
import threading
import uuid


INBOUND = {"listenHost", "listenPort", "fixedTarget", "connectTimeoutMs", "heartbeatTimeoutMs", "stallTimeoutMs",
           "maxConnections"}


def configuration(identity, routes, *, components=None, selected=None, routePolicy="locked", networkID="wifi/a",
                  **settings):
    """只有一个出口的运行配置，在回环的动态端口监听，全部目标都经过出口。

    `identity` 是出口的 serverName、caFile 和 tokenFile。没有写明 `selected` 时选用第一条线路。其余参数是业务配置的
    顶层字段，入口的各项直接写名称。
    """
    inbound = {"listenPort": 0, "connectTimeoutMs": 10000, "heartbeatTimeoutMs": 30000, "stallTimeoutMs": 30000}
    inbound.update((name, settings.pop(name)) for name in INBOUND & settings.keys())
    return {"networkID": networkID, "components": components or {}, "configuration": {
        "version": 2, "inbound": inbound, "endpoints": [{"id": "exit", **identity}],
        "routes": [{"endpointID": "exit", **route} for route in routes],
        "selection": {"routeID": selected or routes[0]["id"], "policy": routePolicy},
        "policy": {"mode": "proxy"}, **settings,
    }}


class Console:
    """一个适配器进程。退出它不影响已经在后台运行的实例。"""

    def __init__(self, core, state, *, env=None, cwd=None, timeout=100):
        self.timeout = timeout
        self.replies = {}
        # 不继承终端里的代理、信任或隧道设置，与应用启动它的方式相同。
        self.process = subprocess.Popen(
            [core, "desktop", "--state-dir", state], cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            env=env or {"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8"},
        )
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def _read(self):
        for line in self.process.stdout:
            packet = json.loads(line)
            self.replies[packet["requestID"]].put(packet)
        for inbox in list(self.replies.values()):
            inbox.put(None)

    def request(self, action, on_progress=None, **fields):
        """返回终态应答，不检查是否成功。"""
        name = str(uuid.uuid4())
        inbox = self.replies[name] = queue.Queue()
        self.process.stdin.write(json.dumps({"requestID": name, "action": action, **fields}).encode() + b"\n")
        self.process.stdin.flush()
        while True:
            packet = inbox.get(timeout=self.timeout)
            if packet is None:
                raise EOFError(f"{action}: 适配器在应答前退出")
            if "progress" not in packet:
                del self.replies[name]
                return packet
            if on_progress:
                on_progress(packet["progress"])

    def call(self, action, **fields):
        """必须成功的请求。"""
        packet = self.request(action, **fields)
        if packet["outcome"] != "succeeded":
            raise AssertionError(f"{action}: {packet}")
        return packet["data"]

    def close(self):
        if self.process.stdin.closed:
            return
        self.process.stdin.close()
        try:
            if self.process.wait(20) != 0:
                raise AssertionError(f"适配器异常退出: {self.process.returncode}")
        finally:
            self.process.kill()
            self.reader.join()
            self.process.stdout.close()
