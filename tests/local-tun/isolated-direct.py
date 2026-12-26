"""Only in a disposable Linux network namespace; never touch a host interface."""
import argparse
import contextlib
import fcntl
import json
import os
from pathlib import Path
import socket
import socketserver
import struct
import sys
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'networking/local-tun/stack/tests'))
import utun

TEST_IP = '192.0.2.9'


def prepare():
    if (sys.platform != "linux" or not Path("/.dockerenv").is_file() or
            os.environ.get("WATARU_ISOLATED_TUN") != "1" or
            socket.if_nameindex() != [(1, "lo")]):
        raise SystemExit("use a disposable --network none Linux container with only lo")
    # Keep the existing 127.0.0.1 listener space for the two SOCKS servers.
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as control:
        add = struct.pack("16sH2x4s16x", b"lo:wataru", socket.AF_INET, socket.inet_aton(TEST_IP))
        fcntl.ioctl(control.fileno(), 0x8916, add)  # SIOCSIFADDR


class Echo(socketserver.StreamRequestHandler):
    def handle(self):
        self.connection.settimeout(4)
        message = self.rfile.read()
        self.server.delivered.append(message)
        self.wfile.write(b"D" + message)


@contextlib.contextmanager
def echo():
    with socketserver.ThreadingTCPServer((TEST_IP, 0), Echo) as server:
        server.delivered = []
        task = threading.Thread(target=server.serve_forever, args=(.03,))
        task.start()
        try:
            yield server
        finally:
            server.shutdown()
            task.join()


def test(args):
    prepare()
    with utun.endpoint(b"A") as first, utun.endpoint(b"B") as second, echo() as target, \
            tempfile.TemporaryDirectory() as work:
        cfg = utun.config(first.port, second.port)
        cfg.update(physical4=socket.if_nametoindex("lo"), activity=True, networks=[TEST_IP])
        cfg['profile']['rules'] = []
        active = Path(work) / 'entries'
        active.write_text(json.dumps(cfg['entries']))
        profile = Path(work) / 'profile'
        cfg.update(activePath=str(active), profilePath=str(profile))
        port = target.server_address[1]
        events = []
        with utun.worker(args, cfg, events, expected_events=14) as dev:
            for i, (action, entry, marker) in enumerate((
                    ("proxy", "first", b"A"), ("proxy", "second", b"B"), ("direct", None, b"D"),
                    ("reject", None, b""), ("proxy", "second", b""))):
                if i == 4:
                    active.write_text(json.dumps([cfg['entries'][0]]))
                rule = dict(id="rule", type="ip", value=TEST_IP, action=action)
                if entry:
                    rule['endpointID'] = entry
                stage = profile.with_suffix(".next")
                stage.write_text(json.dumps(dict(mode="proxy", rules=[rule])))
                stage.replace(profile)
                body = f"transaction-{i}".encode()
                conn = utun.Flow(33000 + i, TEST_IP, port)
                utun.exercise(dev, [(conn, body)])
                assert conn.received == (marker + body if marker else b""), i
        assert first.received == [b"transaction-0"]
        assert second.received == [b"transaction-1"]
        assert target.delivered == [b"transaction-2"]
        sample, = [e for e in events if e["event"] == "flow" and e.get("phase") == "close"
                   and e.get("realIP") == TEST_IP and not e.get('proxyPort')]
        assert sample['upBytes'] == 13 and sample['downBytes'] == 14
        print("PASS same destination A -> B -> scoped direct -> reject -> unavailable, no leak or replay")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument('stack', type=Path)
    parser.add_argument('node', type=Path)
    test(parser.parse_args())
