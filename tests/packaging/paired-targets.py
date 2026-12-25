"""只在隔离 Linux 的回环地址提供目标，从管道把预期值交给 Mac，不向宿主发布端口。"""

import asyncio
import base64
import json
import os
from pathlib import Path
import secrets
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "support"))
from dns import address, query, response


async def main():
    assert os.listdir("/sys/class/net") == ["lo"]
    tag, seen = secrets.token_bytes(16), []
    questions = []
    for version, kind in ((4, 1), (6, 28)):
        packet = query("pair.test", kind, version)
        questions.append((packet, response(packet, [address(version)])))

    async def echo(reader, writer):
        # 等对端的 FIN，再从仍然打开的写半边返回本次实验的随机标记和全部正文。
        body = await reader.read()
        seen.append(body.decode())
        writer.write(tag + body)
        writer.write_eof()
        await writer.drain()
        writer.close()

    async def resolve(reader, writer):
        size, = struct.unpack("!H", await reader.readexactly(2))
        packet = await reader.readexactly(size)
        answer = next(answer for question, answer in questions if question == packet)
        seen.append(struct.unpack("!H", packet[:2])[0])
        writer.write(struct.pack("!H", len(answer)) + answer)
        await writer.drain()
        writer.close()

    servers = [await asyncio.start_server(echo, "127.0.0.1", 8080), await asyncio.start_server(resolve, "127.0.0.1", 53)]
    encoded = [[base64.b64encode(part).decode() for part in pair] for pair in questions]
    print(json.dumps({"tag": base64.b64encode(tag).decode(), "questions": encoded}), flush=True)
    await asyncio.get_running_loop().run_in_executor(None, sys.stdin.read)
    for server in servers:
        server.close()
    assert seen == ["fixed", "transparent", 4, 6], seen


asyncio.run(main())
