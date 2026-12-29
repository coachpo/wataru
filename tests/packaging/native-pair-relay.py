"""断网容器内验证跨包检查的标准流中继，不需要 Mac 应用或 Docker 套接字。"""

from contextlib import contextmanager
import errno
import os
from pathlib import Path
import runpy
import signal
import socket
import subprocess
import sys
from types import SimpleNamespace
import unittest


PAIR = runpy.run_path(str(Path(__file__).with_name("native-pair.py")))


@contextmanager
def listen():
    with socket.socket() as server:
        server.settimeout(5)
        server.bind(("127.0.0.1", 0))
        server.listen()
        yield server


class RelayTests(unittest.TestCase):
    def test_either_peer_can_finish_first(self):
        # 像 docker exec -i 一样只传递标准流，宿主端不能直接半关闭容器里的 TCP。
        linux = SimpleNamespace(command=["bash", "-o", "pipefail", "-c", 'cat | "$@" | cat', "--"])
        for exit_first in (True, False):
            with self.subTest(exit_first=exit_first), listen() as server:
                with PAIR["forward"](linux, server.getsockname()[1]) as port:
                    with socket.create_connection(("127.0.0.1", port), timeout=5) as client, server.accept()[0] as peer:
                        peer.settimeout(5)
                        first, second = (peer, client) if exit_first else (client, peer)
                        for sender, receiver in ((first, second), (second, first)):
                            payload = os.urandom(65537)
                            sender.sendall(payload)
                            sender.shutdown(socket.SHUT_WR)
                            with receiver.makefile("rb") as stream:
                                self.assertEqual(stream.read(), payload)

    def test_upload_error_is_fatal(self):
        # 只写的标准输入会在上传方向触发 EBADF，不能等下行结束或报告成功。
        with listen() as server, open(os.devnull, "wb") as broken:
            cmd = [sys.executable, "-IBc", PAIR["CONNECT"], str(server.getsockname()[1]), "5"]
            result = subprocess.run(cmd, stdin=broken, capture_output=True, timeout=3)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(f"[Errno {errno.EBADF}]".encode(), result.stderr)

    def test_downstream_fin_and_successful_exit_are_both_required(self):
        for size, code, error in ((0, 7, subprocess.CalledProcessError), (5, 0, EOFError)):
            reply = f'import os, sys; os.write(1, ({size}).to_bytes(4, "big")); sys.exit({code})'
            linux = SimpleNamespace(command=[sys.executable, "-IBc", reply])
            with self.subTest(size=size, code=code), self.assertRaises(error):
                with PAIR["forward"](linux, 0) as port:
                    with socket.create_connection(("127.0.0.1", port), timeout=5) as client:
                        client.shutdown(socket.SHUT_WR)
                        self.assertEqual(client.recv(1), b"")

    def test_unfinished_upload_expires(self):
        with listen() as server:
            cmd = [sys.executable, "-IBc", PAIR["CONNECT"], str(server.getsockname()[1]), "1"]
            with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
                try:
                    with server.accept()[0] as peer:
                        peer.shutdown(socket.SHUT_WR)
                        self.assertEqual(child.wait(timeout=4), -signal.SIGALRM)
                finally:
                    child.kill()


if __name__ == "__main__":
    unittest.main()
