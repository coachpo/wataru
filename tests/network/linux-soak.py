"""同一条独占 v7 IP 会话中的双栈回显和资源趋势，非真实跨网络吞吐量。"""

import importlib
import json
import math
import os
from pathlib import Path
import sys
import time


lab = importlib.import_module("linux-tun")
echo = importlib.import_module("linux-echo")
TICKS = os.sysconf("SC_CLK_TCK")
PAYLOAD = 1200


def children(parent):
    # 内核按派生它的线程登记子进程。
    lists = [task.joinpath("children").read_text() for task in Path(f"/proc/{parent}/task").iterdir()]
    return [int(pid) for pids in lists for pid in pids.split()]


def managed_roles():
    # 监管者独立于启动它的适配器，不在实验进程的子树里。专属容器的 PID 空间中只有这一套产品进程。
    roles = {}
    for entry in Path("/proc").iterdir():
        if entry.name.isdigit():
            argv = (entry / "cmdline").read_bytes().split(b"\x00")
            if Path(os.fsdecode(argv[0])).name == "twinferry-core":
                assert roles.setdefault(os.fsdecode(argv[1]), int(entry.name)) == int(entry.name), argv
    helper, = children(roles["server"])
    return {"client": roles["client"], "server": roles["server"], "helper": helper, "supervisor": roles["supervise"]}


def sample(pid):
    root = Path(f"/proc/{pid}")
    stats = (root / "stat").read_text().split()
    memory = {line.split(":")[0]: int(line.split()[1])
              for line in (root / "status").read_text().splitlines()
              if line.startswith(("VmRSS:", "VmHWM:"))}
    return {
        "cpuMs": round((int(stats[13]) + int(stats[14])) * 1000 / TICKS),
        "rssKiB": memory["VmRSS"], "peakKiB": memory["VmHWM"],
        "fd": len(os.listdir(root / "fd")),
    }


def exchange(proc, count, first):
    batch = []
    for seq in range(first, first + count):
        body = seq.to_bytes(8, "big") + os.urandom(PAYLOAD - 8)
        batch.append((4 if seq % 2 == 0 else 6, body))
    frames = b"".join(lab.frame(echo.request(*item)) for item in batch)
    start = time.perf_counter_ns()
    proc.stdin.write(frames)
    proc.stdin.flush()
    responses = [lab.receive(proc) for _ in batch]
    elapsed = time.perf_counter_ns() - start
    for data, item in zip(responses, batch):
        echo.verify(data, *item)
    return elapsed


def soak(helper, seconds):
    lab.require_lab()
    with lab.session(*lab.CLIENTS["managed"], helper) as proc:
        exchange(proc, 32, 0)
        roles = managed_roles()
        initial = {role: sample(pid) for role, pid in roles.items()}
        print(json.dumps({"seconds": 0, "roles": initial}))
        started = time.monotonic()
        deadline = started + seconds
        seq = 32
        # 250 ms 节拍，各轮一个 RTT 样本和一批 32 个大包。单独报告活动时段往返吞吐。
        while time.monotonic() < deadline:
            window_end = min(deadline, time.monotonic() + 60)
            rtt = []
            burst_ns = 0
            while not rtt or time.monotonic() < window_end:
                tick = time.monotonic()
                rtt.append(exchange(proc, 1, seq))
                burst_ns += exchange(proc, 32, seq + 1)
                seq += 33
                time.sleep(max(0, min(window_end, tick + 0.25) - time.monotonic()))
            rtt.sort()
            measured = {role: sample(pid) for role, pid in roles.items()}
            for role, row in measured.items():
                row["cpuMs"] -= initial[role]["cpuMs"]
            print(json.dumps({
                "seconds": round(time.monotonic() - started, 2),
                "bytes": (seq - 32) * PAYLOAD,
                "rttUsP50P95": [round(rtt[math.ceil(p * len(rtt)) - 1] / 1000) for p in (0.50, 0.95)],
                "burstEchoMbit": round(len(rtt) * 32 * PAYLOAD * 8 * 1000 / burst_ns, 2),
                "roles": measured,
            }))
        # 独立的健康探测可能正占用 TLS 描述符；必须在其建链期限内恢复到基线。
        drained = time.monotonic() + 3
        while any(measured[role]["fd"] > initial[role]["fd"] for role in roles):
            assert time.monotonic() < drained, (initial, measured)
            time.sleep(0.01)
            measured = {role: sample(pid) for role, pid in roles.items()}


if __name__ == "__main__":
    soak(sys.argv[1], int(sys.argv[2]))
