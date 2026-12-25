"""Run the actual Rust viewer against a Chromium answer in an offline container."""
import argparse
import contextlib
import http.server
import json
from pathlib import Path
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading

sys.path.insert(0, str(Path(__file__).resolve().parent))
from acceptance import fixture, serve
from direct import LO, require, stop


class Target(socketserver.BaseRequestHandler):
    def handle(self):
        self.server.opens += 1
        self.request.settimeout(5)
        if self.request.recv(4, socket.MSG_WAITALL) == b"ping":
            self.request.sendall(b"pong")


def exercise(examples, chromium, stun, forged):
    with contextlib.ExitStack() as stack:
        target = socketserver.ThreadingTCPServer((LO, 0), Target)
        target.opens = 0
        port = serve(stack, target)
        unavailable = stack.enter_context(socket.socket())
        unavailable.bind((LO, 0))
        refused = unavailable.getsockname()[1]
        args = [examples / "viewer-fixture"]
        if forged:
            args.append("--bad-fingerprint")
        viewer = subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        stack.callback(stop, viewer)
        offer = json.loads(viewer.stdout.readline())
        script = Path(__file__).with_suffix(".js").read_bytes()
        done = threading.Event()
        passed = threading.Event()
        upstream = None

        class Page(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                if self.path == "/offer":
                    body = json.dumps(dict(offer=offer, stun=stun, forged=forged, port=port, refused=refused)).encode()
                    mime = "application/json"
                else:
                    body = b"<!doctype html><script>" + script + b"</script>"
                    mime = "text/html"
                self.send_response(200)
                self.send_header("Content-Type", mime)
                self.send_header("Cache-Control", "no-store")
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self):
                nonlocal upstream
                body = self.rfile.read(int(self.headers["Content-Length"]))
                if self.path == "/answer":
                    viewer.stdin.write(json.dumps([json.loads(body), port, refused]).encode() + b"\n")
                    viewer.stdin.close()
                    self.send_response(204 if viewer.wait(timeout=35) == 0 else 500)
                elif self.path == "/refused":
                    try:
                        with socket.create_connection((LO, refused), timeout=5):
                            self.send_response(500)
                    except ConnectionRefusedError:
                        self.send_response(204)
                elif self.path == "/open" and upstream is None and not forged:
                    # Only the synthetic server created here is reachable, regardless of the SYN.
                    upstream = stack.enter_context(socket.create_connection((LO, port), timeout=5))
                    self.send_response(204)
                elif self.path == "/data" and upstream and body == b"ping":
                    upstream.sendall(body)
                    reply = upstream.recv(4, socket.MSG_WAITALL)
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(reply)))
                    self.end_headers()
                    self.wfile.write(reply)
                    return
                elif self.path == "/fin" and upstream:
                    upstream.close()
                    self.send_response(204)
                else:
                    if self.path == "/result" and body == b"true":
                        passed.set()
                    self.send_response(204)
                    done.set()
                self.end_headers()

        http_port = serve(stack, http.server.ThreadingHTTPServer((LO, 0), Page))
        profile = stack.enter_context(tempfile.TemporaryDirectory())
        browser = subprocess.Popen([chromium, "--headless", "--no-first-run",
                                    "--allow-loopback-in-peer-connection",
                                    "--disable-features=WebRtcHideLocalIpsWithMdns",
                                    "--force-webrtc-ip-handling-policy=default",
                                    "--user-data-dir=" + profile, f"http://{LO}:{http_port}/"],
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        stack.callback(stop, browser)
        require(done.wait(45), "timed out waiting for Chromium")
        require(passed.is_set() and viewer.returncode == 0, "Chromium answer check failed")
        require(target.opens == (0 if forged else 1), "unexpected target connection count")
        print("PASS: active answer, " + ("invalid fingerprint rejected" if forged
                                         else "odd IDs, Echo, SYN rejection and success, malformed ACK, TCP DATA, FIN"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bin", type=Path)
    parser.add_argument("--chromium", required=True)
    args = parser.parse_args()
    require({p.name for p in Path("/sys/class/net").iterdir()} == {"lo"}, "run with --network none")
    examples = args.bin / "examples"
    with tempfile.TemporaryDirectory() as work, contextlib.ExitStack() as stack:
        stun = fixture(stack, examples / "relay-fixture", work, "udp")["address"]
        for forged in (False, True):
            exercise(examples, args.chromium, stun, forged)


if __name__ == "__main__":
    main()
