"""Mac Rust client to Linux Rust host, with no external network, routes or ports.

Arguments: MAC_BIN LINUX_BIN [--tunnel SIMPLE_TUNNEL [--direct-account [--contract CONTRACT]]].
The optional mode runs the Mac Node client and Linux Node server from copies.
Only the synthetic identity, WebSocket and TURN/TLS fixtures cross the isolated
test boundary over docker exec pipes. Neither the application port nor the target
is forwarded by the test. Requires explicit permission for native loopback tests.
"""
import argparse
import contextlib
import http.client
import http.server
import json
import os
from pathlib import Path
import secrets
import selectors
import shutil
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import urlparse

DOCKER = ["docker", "--context", "orbstack"]
LO = "127.0.0.1"
LIMIT = 35


def require(condition, note):
    if not condition:
        raise AssertionError(note)


def read_line(stream):
    with selectors.DefaultSelector() as selector:
        selector.register(stream, selectors.EVENT_READ)
        require(selector.select(LIMIT), "fixture readiness timeout")
        return json.loads(stream.readline())


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=6)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
            raise


def direct_identity(role, endpoint):
    return (f'[identity]\nprofile="{role}"\n[identity.direct]\napi_base="{endpoint}"\n'
            f'api_ca="ca.pem"\ndevice_name="{role}"\nstate_file="{role}.account.json"\n')


def guest(tunnel, direct_account, contract):
    # The guest receives no host configuration or credentials.
    require({n for _, n in socket.if_nameindex()} == {"lo"}, "use --network none")
    instance = secrets.token_hex(16)
    seen = []
    ended = []
    if tunnel:
        sys.path.insert(0, "/lab")
        import four_process

    class Target(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            seen.append(self.path)
            if tunnel and self.path.startswith("/hold/"):
                # The last byte is deliberately withheld until the relay outage
                # breaks this exact connection. No successful EOF is possible.
                marker = four_process.PREFIX + self.path.encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(marker) + 1))
                self.end_headers()
                self.wfile.write(marker)
                self.connection.settimeout(30)
                try:
                    if self.connection.recv(1) == b"":
                        ended.append(self.path)
                except ConnectionResetError:
                    ended.append(self.path)
                return
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps([instance, self.path]).encode())

    with contextlib.ExitStack() as stack:
        root = Path("/tmp/guest")
        root.mkdir()
        os.chdir(root)
        server = stack.enter_context(http.server.ThreadingHTTPServer((LO, 8080), Target))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        stack.callback(server.shutdown)

        def spawn(*args):
            p = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
            stack.callback(stop, p)
            return p

        turn = spawn("/lab/relay-fixture", root, "tls")
        port = int(read_line(turn.stdout)["address"].split(":")[-1])
        if direct_account:
            sys.path.insert(0, "/lab/tests")
            import direct
            direct.write_mapping_options(root, contract)
        coordinator = spawn("/lab/direct-fixture" if direct_account else "/lab/uu-fixture",
                            root, root / "ice.json")
        info = read_line(coordinator.stdout)
        require(info["ready"], "coordinator not ready")
        accounts = None
        ports = {}
        if direct_account:
            accounts = direct.Accounts(root,info["url"],False,False,contract=contract)
            accounts.client_os = "macos"
            endpoint = accounts.start(stack)
            ports = dict(https=urlparse(endpoint).port, wss=urlparse(info["url"]).port)
            for kind, number in ports.items():
                Path(kind + ".port").write_text(str(number))
        if tunnel:
            node = four_process.start_node(stack, Path("/lab"), root, os.environ, stop, "server")
        target = 39821 if tunnel else 8080
        config = root / "host.toml"
        identity = (direct_identity("host",endpoint) if direct_account else
                    '[identity]\nprofile="host"\nprovider="provider.sock"\n')
        config.write_text(identity + '[session]\nloopback_only=true\nsignaling_ca="ca.pem"\n'
                          f'turn_ca="turn-ca.pem"\n[services.http]\ntarget="127.0.0.1:{target}"\n')
        host = "/lab/uu-host"
        if accounts:
            direct.login([host,"login","--config",config], accounts)
            accounts.confirm.clear()
        else:
            subprocess.check_output([host,"login","--config",config], timeout=LIMIT)
        rust = spawn(host,"run","--config",config)
        if accounts:
            direct.wait_until(lambda: (root / "online-1").exists(), "host room_info")
        print(json.dumps(dict(instance=instance, turn=port, ca=Path("ca.pem").read_text(),
                              turn_ca=Path("turn-ca.pem").read_text(), **ports)), flush=True)
        if tunnel:
            four_process.guest_control(turn, rust, node, config, seen, ended, accounts)
            if accounts:
                require(not accounts.errors and accounts.count[accounts.registration_op] == 2
                        and accounts.count["login/by_qrcode"] == 2
                        and accounts.count["room/create"] >= 3
                        and accounts.count["room/join/by_device/host"] >= 2,
                        "unexpected account or room lifecycle")
        elif sys.stdin.readline():
            state = json.loads(subprocess.check_output([host,"status","--config",config],timeout=5))
            print(json.dumps({"requests":seen,"route":state["route"]}),flush=True)
            sys.stdin.readline()
    if tunnel:
        require(node.returncode == rust.returncode == 0, "unclean Linux exit")
        four_process.reaped(config, 39821, 8080)
        print(json.dumps({"released": True}), flush=True)


def copy(read_fd, write_fd):
    try:
        while True:
            data = os.read(read_fd, 65536)
            if not data:
                return
            while data:
                data = data[os.write(write_fd, data):]
    except OSError:
        return


def endpoint(which):
    os.chdir("/tmp/guest")
    # Destinations can only be listeners created by the Linux fixtures.
    if which == "identity":
        with socket.socket(socket.AF_UNIX) as s:
            s.connect("provider.sock")
            s.sendall(sys.stdin.buffer.readline())
            reply = s.makefile("rb").readline()
        data = json.loads(reply).get("data")
        if isinstance(data, dict) and "signaling_server" in data:
            port = urlparse(data["signaling_server"]).port
            Path("wss.port").write_text(str(port))
        sys.stdout.buffer.write(reply)
        return
    if which in ("wss", "https"):
        port = int(Path(which + ".port").read_text())
    elif which == "turn":
        url = json.loads(Path("ice.json").read_text())["iceServers"][0]["urls"][0]
        port = int(url.split("?")[0].split(":")[-1])
    else:
        raise ValueError(which)
    with socket.create_connection((LO,port),timeout=LIMIT) as s:
        s.settimeout(None)
        def forward_to_socket():
            copy(0,s.fileno())
            with contextlib.suppress(OSError):
                s.shutdown(socket.SHUT_WR)
        threading.Thread(target=forward_to_socket,daemon=True).start()
        copy(s.fileno(),1)


def native(mac, linux, tunnel, direct_account, contract):
    name = "uu-pair-" + secrets.token_hex(6)
    # Finish the guest (including its finally/SIGCONT) before joining docker
    # exec readers. A lost control reply must not leave them blocked on TURN.
    with tempfile.TemporaryDirectory(prefix="uu-mac-", dir="/tmp") as work, \
            contextlib.ExitStack() as bridges, contextlib.ExitStack() as stack:
        root = Path(work)
        lab = root / "lab"
        lab.mkdir()
        fixture = "examples/direct-fixture" if direct_account else "examples/uu-fixture"
        for f in ["uu-host","examples/relay-fixture",fixture]:
            shutil.copy2(linux / f, lab / Path(f).name)
        shutil.copy2(mac / "uu-client", root / "uu-client")
        shutil.copy2(__file__,lab / "check.py")
        if tunnel:
            sys.path.insert(0, str(Path(__file__).resolve().parent))
            import four_process
            shutil.copy2(four_process.__file__, lab / "four_process.py")
            four_process.stage(tunnel, root, lab)
        if direct_account:
            import direct
            (lab / "tests").mkdir()
            for f in ["direct.py", "acceptance.py"]:
                shutil.copy2(Path(__file__).with_name(f), lab / "tests" / f)
            if contract == "netease":
                profile = direct.NETEASE_PROFILE
                (lab / profile).parent.mkdir(parents=True)
                shutil.copy2(Path(__file__).resolve().parent.parent / profile, lab / profile)
        command = ["python3","-IB","/lab/check.py"]
        mode = "guest-direct" if direct_account else "guest-tunnel" if tunnel else "guest"
        proc = subprocess.Popen(DOCKER + ["run","--pull=never","--init","--rm","--network","none","-i",
            "--name",name,"-v",str(lab)+":/lab:ro","-e","HOME=/tmp/user","-e","TUNNEL_ENV=/tmp/unused",
            "-e","TUNNEL_STATE_DIR=/tmp/state","node:24-bookworm",*command,mode,contract],
            stdin=subprocess.PIPE,stdout=subprocess.PIPE)
        def finish():
            with contextlib.suppress(BrokenPipeError):
                proc.stdin.close()
            try:
                require(proc.wait(timeout=10)==0,"guest failed")
            except subprocess.TimeoutExpired:
                subprocess.run(DOCKER+["stop","-t","2",name],check=True)
                proc.wait(timeout=5)
                raise
        stack.callback(finish)
        ready=read_line(proc.stdout)
        def rpc(op):
            proc.stdin.write((op + "\n").encode())
            proc.stdin.flush()
            return read_line(proc.stdout)
        (root / "ca.pem").write_text(ready["ca"])
        (root / "turn-ca.pem").write_text(ready["turn_ca"])
        exec_guest = DOCKER+["exec","-i",name,*command]
        local_ports={}

        def expose(kind):
            class Service(socketserver.BaseRequestHandler):
                def handle(self):
                    pipe=subprocess.Popen([*exec_guest,kind],stdin=subprocess.PIPE,stdout=subprocess.PIPE)
                    try:
                        def forward_to_guest():
                            copy(self.request.fileno(),pipe.stdin.fileno())
                            with contextlib.suppress(BrokenPipeError):
                                pipe.stdin.close()
                        thread=threading.Thread(target=forward_to_guest,daemon=True)
                        thread.start()
                        copy(pipe.stdout.fileno(),self.request.fileno())
                        self.request.shutdown(socket.SHUT_RDWR)
                    except OSError:
                        pass
                    finally:
                        stop(pipe)
                        thread.join(timeout=3)
            # Keep the WSS and TURN addresses embedded in signed-in signaling
            # intact. Only the provider fixture can rewrite its own grants.
            port = ready[kind] if direct_account and kind != "https" else 0
            service=bridges.enter_context(socketserver.ThreadingTCPServer((LO,port),Service))
            threading.Thread(target=service.serve_forever,daemon=True).start()
            bridges.callback(service.shutdown)
            local_ports[kind]=service.server_address[1]
        expose("turn")
        expose("wss")
        if direct_account:
            expose("https")

        class Provider(socketserver.StreamRequestHandler):
            def handle(self):
                req=self.rfile.readline()
                data=json.loads(subprocess.check_output([*exec_guest,"identity"],input=req,timeout=10))
                if json.loads(req)["action"]=="room":
                    room=data["data"]
                    ws=room["signaling_server"]
                    room["signaling_server"]=ws.replace(":"+str(urlparse(ws).port)+"/",":"+str(local_ports["wss"])+"/")
                    urls=room["ice"]["iceServers"][0]["urls"]
                    urls[0]=urls[0].replace(":"+str(ready["turn"])+"?",":"+str(local_ports["turn"])+"?")
                self.wfile.write(json.dumps(data).encode()+b"\n")

        with contextlib.ExitStack() as session:
            if direct_account:
                identity = direct_identity("client",f"https://{LO}:{local_ports['https']}")
            else:
                provider = session.enter_context(socketserver.UnixStreamServer(str(root/"provider.sock"),Provider))
                threading.Thread(target=provider.serve_forever,daemon=True).start()
                session.callback(provider.shutdown)
                identity = '[identity]\nprofile="client"\nprovider="provider.sock"\n'
            cfg=root/"client.toml"
            port = four_process.mapping_port() if tunnel else 18080
            cfg.write_text(identity + '[session]\ndevice="host"\nloopback_only=true\nsignaling_ca="ca.pem"\n'
                           f'turn_ca="turn-ca.pem"\n[[mapping]]\nservice="http"\nlisten="127.0.0.1:{port}"\n')
            env=dict(HOME=work,CFFIXED_USER_HOME=work,TMPDIR=work,PATH="/usr/bin:/bin",
                     TUNNEL_ENV=work+"/unused",TUNNEL_STATE_DIR=work+"/state")
            def cli(action):
                return [root/"uu-client",action,"--config",cfg]
            if direct_account:
                class RemoteConfirm(threading.Event):
                    def set(self):
                        require(rpc("confirm") == {"confirmed":True}, "QR confirmation failed")
                        super().set()
                from types import SimpleNamespace
                challenge = SimpleNamespace(confirm=RemoteConfirm(),decode_qr=False)
                direct.login(cli("login"),challenge,environment=env)
                devices = subprocess.check_output(cli("devices"),env=env,cwd=root,timeout=LIMIT)
                require(json.loads(devices) == [{"id":"host", "online":True}], "host not online")
            else:
                subprocess.check_output(cli("login"),env=env,cwd=root,timeout=LIMIT)
            client=subprocess.Popen(cli("run"),stdin=subprocess.DEVNULL,env=env,cwd=root,
                                    start_new_session=True)
            session.callback(stop,client)
            end=time.monotonic()+LIMIT
            while time.monotonic()<end:
                require(client.poll() is None,"Mac client exited")
                state=json.loads(subprocess.check_output(cli("status"),env=env,cwd=root,timeout=5))
                if state["session"]=="connected":
                    break
                time.sleep(0.1)
            require(state["session"]=="connected" and state["route"]=="relay",state)
            if tunnel:
                node = four_process.start_node(session, root, root, env, stop, "client", port)
                report = four_process.verify(ready["instance"], node, client, cfg, rpc, env, port)
                stop(node)
                require(node.returncode == 0, "unclean Mac Node exit")
            else:
                token="/probe/"+secrets.token_hex(12)
                with contextlib.closing(http.client.HTTPConnection(LO,18080,timeout=LIMIT)) as http_conn:
                    http_conn.request("GET",token)
                    resp=http_conn.getresponse()
                    require(resp.status==200 and json.load(resp)==[ready["instance"],token],"origin mismatch")
                observed=rpc("check")
                require(observed=={"route":"relay","requests":[token]},observed)
                report={"instance":ready["instance"],"probe":token}
            stop(client)
            require(client.returncode==0,"unclean client exit")
            if tunnel:
                four_process.reaped(cfg, 18080, port)
                require(rpc("finish") == {"released": True}, "Linux resources not released")
    require(not root.exists(), "temporary test directory not removed")
    left = subprocess.check_output(DOCKER + ["ps", "-aq", "--filter", "name=^/" + name + "$"], timeout=10)
    require(not left.strip(), "guest container not removed")
    report.update(client="macOS:18080", host="Linux:8080", relay="local TURN/TLS",
                  four_process=bool(tunnel), direct_account=direct_account, passed=True)
    if direct_account:
        report["contract"] = contract
    print(json.dumps(report))


if __name__=="__main__":
    if sys.platform=="darwin":
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("mac", type=Path)
        parser.add_argument("linux", type=Path)
        parser.add_argument("--tunnel", type=Path)
        parser.add_argument("--direct-account", action="store_true")
        parser.add_argument("--contract", choices=["loopback", "netease"],
                            help="expected direct-account metadata in the two loopback builds")
        args = parser.parse_args()
        if args.direct_account and not args.tunnel:
            parser.error("--direct-account requires --tunnel")
        if args.contract and not args.direct_account:
            parser.error("--contract requires --direct-account")
        native(args.mac.resolve(), args.linux.resolve(), args.tunnel, args.direct_account,
               args.contract or "loopback")
    elif sys.platform=="linux" and Path("/lab/check.py").is_file():
        if len(sys.argv) == 3 and sys.argv[1] in ("guest","guest-tunnel","guest-direct"):
            mode, contract = sys.argv[1:]
            guest(mode != "guest", mode == "guest-direct", contract)
        elif len(sys.argv) == 2:
            endpoint(sys.argv[1])
        else:
            raise SystemExit(__doc__)
    else:
        raise SystemExit(__doc__)
