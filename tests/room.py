"""Account rooms over WSS for a host and its viewers, all real processes.

Every payload except the room's own identifiers passes through unchanged, so
neither end can rely on the other being built from the same source.
"""
import asyncio
import base64
import hashlib
import json
import ssl
import threading

from direct import LO, require

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


class WebSocket:
    def __init__(self, reader, writer):
        self.reader = reader
        self.writer = writer

    async def upgrade(self):
        head = (await self.reader.readuntil(b"\r\n\r\n")).decode().split("\r\n")
        headers = dict(line.lower().split(": ", 1) for line in head[1:] if line)
        key = next(line.split(": ", 1)[1] for line in head if line.lower().startswith("sec-websocket-key"))
        accept = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
        self.writer.write(("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
                           f"Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").encode())
        return head[0].split()[1], headers

    def send(self, data, opcode=None):
        if self.writer.is_closing():
            return
        payload = data.encode() if isinstance(data, str) else data
        opcode = opcode or (1 if isinstance(data, str) else 2)
        size = len(payload)
        if size < 126:
            length = bytes([size])
        elif size < 65536:
            length = b"\x7e" + size.to_bytes(2, "big")
        else:
            length = b"\x7f" + size.to_bytes(8, "big")
        self.writer.write(bytes([0x80 | opcode]) + length + payload)

    async def receive(self):
        """The next text or binary message, or None once the peer has closed."""
        while True:
            first, second = await self.reader.readexactly(2)
            require(first & 0x80 and second & 0x80, "fragmented or unmasked frame")
            size = second & 0x7f
            if size > 125:
                size = int.from_bytes(await self.reader.readexactly(2 if size == 126 else 8), "big")
            mask = await self.reader.readexactly(4)
            data = bytes(b ^ mask[i % 4] for i, b in enumerate(await self.reader.readexactly(size)))
            opcode = first & 0x0f
            if opcode == 8:
                return None
            if opcode == 9:
                self.send(data, 10)
            elif opcode in (1, 2):
                return data.decode() if opcode == 1 else data


def packet(text, kind):
    require(text.startswith(kind), "unexpected packet: " + text[:20])
    number, _, body = text[len(kind):].partition("[")
    return int(number) if number else None, json.loads("[" + body)


class Rooms:
    """One device's room at a time. Faults are injected between messages."""

    def __init__(self, base, certificate, key, ice):
        self.base = base
        self.ice = ice
        self.viewer_ice = ice
        self.tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.tls.load_cert_chain(certificate, key)
        self.loop = asyncio.new_event_loop()
        self.host = None
        self.viewers = {}
        self.generation = 0
        self.requests = 0
        # Faults: a refused control request, a host that never sees one and a
        # service that does not report a lost connection to the other side.
        self.refusal = None
        self.silent = False
        self.quiet = False
        self.errors = []

    def start(self, stack):
        ready = threading.Event()

        async def listen():
            self.server = await asyncio.start_server(self.serve, LO, 0, ssl=self.tls)
            self.url = "wss://%s:%s" % self.server.sockets[0].getsockname()
            ready.set()

        def run():
            asyncio.set_event_loop(self.loop)
            self.loop.run_until_complete(listen())
            self.loop.run_forever()

        thread = threading.Thread(target=run, daemon=True)
        thread.start()
        require(ready.wait(5), "room service did not start")
        stack.callback(thread.join, 5)
        stack.callback(self.loop.call_soon_threadsafe, self.loop.stop)
        return self.url

    def call(self, function, *args):
        async def invoke():
            return function(*args)
        return asyncio.run_coroutine_threadsafe(invoke(), self.loop).result(5)

    def cut(self, role):
        """Drop a WSS connection without a closing handshake."""
        def drop():
            for ws in [self.host] if role == "host" else self.viewers.values():
                ws.writer.transport.abort()
        self.call(drop)

    def tell(self, role, name, body):
        def event():
            for ws in [self.host] if role == "host" else self.viewers.values():
                ws.send("42" + json.dumps([name, body]))
        self.call(event)

    async def serve(self, reader, writer):
        ws = WebSocket(reader, writer)
        try:
            path, headers = await ws.upgrade()
            require(path == "/socket.io/?transport=websocket&EIO=4", "wrong signaling path")
            grants = {role: self.base / f"{role}.grant" for role in ("host", "client")}
            role = next(r for r, file in grants.items()
                        if file.exists() and file.read_text() == headers["x-nrd-auth"])
            grants[role].unlink()
            # No timeout may stand in for an event that was never sent.
            ws.send('0{"sid":"offline","pingInterval":1000,"pingTimeout":90000}')
            require(await ws.receive() == "40", "missing namespace request")
            ws.send('40{"sid":"offline"}')
            await (self.serve_host if role == "host" else self.serve_viewer)(ws)
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        except (AssertionError, KeyError, StopIteration, ValueError) as error:
            self.errors.append(repr(error))
        finally:
            writer.close()

    async def messages(self, ws):
        async def ping():
            while True:
                ws.send("2")
                await asyncio.sleep(1)
        beat = asyncio.ensure_future(ping())
        try:
            while (message := await ws.receive()) is not None:
                if message == "41":
                    return
                if message != "3":
                    yield message
        finally:
            beat.cancel()

    async def serve_host(self, ws):
        number, body = packet(await ws.receive(), "42")
        require(body == ["room_info"], "expected the host to publish its room")
        ws.send(f"43{number}" + json.dumps([{"room_id": "fixture", "publisher": {}}]))
        self.generation += 1
        online = self.base / f"online-{self.generation}"
        online.touch()
        self.host = ws
        try:
            async for message in self.messages(ws):
                number, body = packet(message, "42")
                if body[0] == "refresh_reconnect_key":
                    ws.send(f"43{number}" + json.dumps(["success", {"reconnect_key": "offline"}]))
                    continue
                viewer = self.viewers.get(self.route(body, "viewer"))
                if viewer:
                    viewer.send("42" + json.dumps(["soac", {**body[1], "client_id": "host"}]))
        finally:
            online.unlink()
            if self.host is ws:
                self.host = None
            if not self.quiet:
                for ice, viewer in self.viewers.items():
                    viewer.send("42" + json.dumps(["left", {"client_id": "host", "ice_id": ice}]))

    def route(self, body, peer):
        name, header = body
        require(name == "soac" and header["client_id"] == peer, "misdirected event")
        require(header["data"]["type"] in ("offer", "answer", "candidate"), "unknown event")
        return header["data"]["ice_id"]

    async def serve_viewer(self, ws):
        number, (name, request) = packet(await ws.receive(), "451-")
        options = await ws.receive()
        require(name == "control" and set(request) == {"app_control_id", "app_data", "streamer_data"},
                "unexpected tool request")
        require(request["app_data"] == {"_placeholder": True, "num": 0} and options[:3] == b"\x04\x08\x09",
                "the request does not ask for port mapping")
        self.requests += 1
        if self.refusal:
            ws.send(f"43{number}" + json.dumps(["fail", {"code": self.refusal}]))
            await ws.receive()
            return
        ice = f"ice-{self.requests}"
        self.viewers[ice] = ws
        ws.send(f"43{number}" + json.dumps(["success", {**self.viewer_ice, "ice_id": ice, "client_id": "host"}]))
        if self.host and not self.silent:
            self.host.send("451-" + json.dumps(["be-controlled", {
                **self.ice, "ice_id": ice, "client_id": "viewer",
                "app_control_id": request["app_control_id"], "app_data": request["app_data"]}]))
            self.host.send(options)
        try:
            async for message in self.messages(ws):
                _, body = packet(message, "42")
                require(self.route(body, "host") == ice, "unscoped event")
                if self.host and not self.silent:
                    self.host.send("42" + json.dumps(["soac", {**body[1], "client_id": "viewer"}]))
        finally:
            del self.viewers[ice]
            if self.host and not self.quiet:
                self.host.send("42" + json.dumps(["released", {"client_id": "viewer", "ice_id": ice}]))
