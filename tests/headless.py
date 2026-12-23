"""Two disposable, networkless Linux containers: SSH enrollment, then cold resume.

Keep only a test volume containing the synthetic account and the test issuer's
independent ledger. Never run this harness with real accounts or host paths.
"""
import argparse
import contextlib
import http.server
import json
import os
from pathlib import Path
import pwd
import secrets
import selectors
import shlex
import shutil
import socket
import socketserver
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from acceptance import LO, Origin, TIMEOUT, request, require, serve, stop, wait_until
from direct import Accounts, DirectRun, TrackedBinary, login, observe_terminal, write_mapping_options


def ssh_login(suite, accounts):
    """One forced command on a loopback socket. No host SSH config or credentials."""
    user = pwd.getpwnam("uu-qr-test")
    require(user.pw_uid != 0 and user.pw_dir == "/home/uu-qr-test", "need a disposable SSH user")
    with tempfile.TemporaryDirectory(dir=user.pw_dir) as work, contextlib.ExitStack() as stack:
        root = suite.base
        home = Path(work)
        for key in ["server", "operator"]:
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", root / key],
                           check=True, stdin=subprocess.DEVNULL)
        files = [root / "operator.pub",suite.bin / "uu-host"]
        if not accounts.issuer_fixture:
            files.extend([root / "host.toml",root / "ca.pem"])
        for source in files:
            shutil.copy2(source, home / source.name)
        os.chown(home, user.pw_uid, user.pw_gid)
        args = [str(home / "uu-host"), "login"]
        if not accounts.issuer_fixture:
            args.extend(["--config", str(home / "host.toml")])
        command = shlex.join(args)
        with socket.socket() as reserve:
            reserve.bind((LO, 0))
            port = reserve.getsockname()[1]
        config = root / "sshd_config"
        config.write_text(f"""ListenAddress {LO}
Port {port}
PidFile {root}/sshd.pid
HostKey {root}/server
AllowUsers {user.pw_name}
AuthenticationMethods publickey
AuthorizedKeysFile {home}/operator.pub
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin no
PermitTTY yes
DisableForwarding yes
ForceCommand umask 000; {command} > {home}/result
""")
        server = subprocess.Popen([shutil.which("sshd"), "-D", "-e", "-f", config],
                                  stdin=subprocess.DEVNULL, stderr=subprocess.PIPE)
        stack.callback(stop, server)
        with selectors.DefaultSelector() as selector:
            selector.register(server.stderr, selectors.EVENT_READ)
            require(selector.select(8) and b"Server listening on 127.0.0.1" in server.stderr.readline(),
                    "isolated SSH server did not start")
        known = root / "known_hosts"
        known.write_text(f"[{LO}]:{port} " + (root / "server.pub").read_text())
        operator = subprocess.Popen(
            ["ssh", "-tt", "-F", "/dev/null", "-p", str(port), "-i", root / "operator",
             "-oBatchMode=yes", "-oIdentitiesOnly=yes", "-oStrictHostKeyChecking=yes",
             "-oGlobalKnownHostsFile=/dev/null", "-oUserKnownHostsFile=" + str(known),
             user.pw_name + "@" + LO, "login"],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        stack.callback(stop, operator)
        seen = bytearray()
        with selectors.DefaultSelector() as selector:
            selector.register(operator.stdout, selectors.EVENT_READ)
            while not accounts.confirm.is_set():
                require(selector.select(TIMEOUT), "no SSH terminal QR")
                fragment = os.read(operator.stdout.fileno(), 8192)
                if not fragment:
                    break
                seen.extend(fragment)
                observe_terminal(seen, accounts)
        _, err = operator.communicate(timeout=TIMEOUT)
        stop(server)
        _, log = server.communicate(timeout=TIMEOUT)
        if operator.returncode or server.returncode or not accounts.confirm.is_set():
            raise AssertionError(f"isolated SSH login failed, ssh={operator.returncode} "
                                 f"sshd={server.returncode} confirmed={accounts.confirm.is_set()}: " +
                                 (err + log).decode(errors="replace")[-800:])
        require(json.loads((home / "result").read_text()) == {"state":"authorized"},
                "SSH login did not authorize")
        if accounts.issuer_fixture:
            device_dir = Path(user.pw_dir) / ".local/state/uu-transport"
            stored = device_dir / "host.account.json"
            require(device_dir.stat().st_mode & 0o777 == 0o700, "default device directory not private")
            for path in [stored, Path(str(stored)+".login.lock"), Path(str(stored)+".write.lock")]:
                require(path.stat().st_uid == user.pw_uid and path.stat().st_mode & 0o777 == 0o600,
                        "wrong default account file owner or mode")
            require(not (home / "host.toml").exists() and not (home / "ca.pem").exists(),
                    "SSH operator received a runtime profile or CA file")
            requests = accounts.count["requests"]
            status = subprocess.check_output(
                [home / "uu-host","status"], cwd=home, user=user.pw_uid, group=user.pw_gid,
                extra_groups=[], env={"HOME":user.pw_dir}, stdin=subprocess.DEVNULL,
                start_new_session=True, timeout=TIMEOUT)
            require(json.loads(status) == {"role":"host","identity":"authorized"}
                    and accounts.count["requests"] == requests,
                    "same-user restart from a different directory lost the saved login")
        else:
            stored = home / "host.json"
        require(stored.stat().st_mode & 0o077 == 0, "account readable by other users")
        suite.account_path("host").parent.mkdir(mode=0o700,parents=True,exist_ok=True)
        shutil.copy2(stored, suite.account_path("host"))
        suite.check_state("host")


def enroll(suite, accounts, state):
    state.mkdir()
    ssh_login(suite, accounts)
    require(not accounts.errors and accounts.count[accounts.registration_op] == 1
            and accounts.count["login/by_qrcode"] == 1, "unexpected enrollment")
    shutil.copy2(suite.account_path("host"), state / "host.json")
    # Keep the mock server's independent database out of the endpoint's root.
    (state / "issuer.json").write_text(json.dumps({
        "container":socket.gethostname(), "install":accounts.installs["host"],
        "issued":accounts.tokens["host"],
    }))
    return {"phase":"enroll", "ssh_pty":True, "qr_decoded":True, "registered":1,
            "same_user_offline_status":bool(accounts.issuer_fixture)}


def cold_host(suite):
    """No /dev/tty, display libraries, shell, or system configuration in this root."""
    host = suite.bin / "uu-host"
    shutil.copy2(host, suite.base / "uu-host")
    libs = []
    for line in subprocess.check_output(["ldd", host], text=True).splitlines():
        name = line.split("=>")[-1].strip().split()[0]
        if not name.startswith("/"):
            continue
        lib = Path(name)
        require(lib.name in ("libc.so.6","libm.so.6","libgcc_s.so.1")
                or lib.name.startswith("ld-linux-"), "unexpected runtime library: " + name)
        dest = suite.base / name[1:]
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(lib, dest)
        libs.append(lib.name)
    proc = suite.launch("host", ["/usr/sbin/chroot", suite.base, "/uu-host", "run",
                                 "--config", "/host.toml"],
                        start_new_session=True, env={"HOME":"/", "TUNNEL_ENV":"/unused",
                                                      "TUNNEL_STATE_DIR":"/unused-state"})
    return proc, sorted(libs)


def resume(suite, accounts, state, origin, binary):
    ledger = json.loads((state / "issuer.json").read_text())
    require(ledger["container"] != socket.gethostname(), "use a fresh container for cold start")
    accounts.installs["host"] = tuple(ledger["install"])
    accounts.tokens["host"] = ledger["issued"]
    suite.account_path("host").parent.mkdir(mode=0o700,parents=True,exist_ok=True)
    shutil.copy2(state / "host.json", suite.account_path("host"))
    if accounts.issuer_fixture:
        require(suite.bare_status("host") == {"role":"host","identity":"authorized"},
                "default account not restored")
        require(suite.bare_status("client") == {"role":"client","identity":"login_required"},
                "default host account crossed roles")
    require(suite.cli("host", "status")["identity"] == "authorized", "lost stored login")
    suite.host, libs = cold_host(suite)
    suite.online()
    proc = Path("/proc") / str(suite.host.pid)
    require((proc / "root").resolve() == suite.base and (proc / "stat").read_text().split()[6] == "0",
            "host is not detached inside its minimal root")
    require(accounts.count[accounts.registration_op] == accounts.count["qrcode/gen/login"] == 0,
            "noninteractive boot attempted a fresh registration or login")
    login(suite.command("client","login"), accounts)
    require(suite.cli("client","devices") == [{"id":"host", "online":True}], "host not listed")
    suite.client = suite.start("client")
    suite.connected()
    token = secrets.token_urlsafe(32)
    server = suite.node("server",token)
    client = suite.node("client",token)
    first = request(origin, 18080)
    suite.drain()
    host_generation = suite.status("host")["generation"]
    descriptors = lambda: len(list((proc / "fd").iterdir()))
    before = descriptors()

    # Revocation must reach the running host, not just its next CLI query.
    with suite.interrupted():
        (suite.base / "expire-host").touch()
        wait_until(lambda: suite.status("host").get("session") == "waiting_login",
                   "host ignored account expiration")
    offline = suite.status("host")
    require(not offline["listeners"] and all(offline["streams"][k] == 0 for k in
            ("active","draining","connecting")), "live connections after expiration")
    require(accounts.count["qrcode/gen/login"] == 1, "automatic login after expiration")
    denied = subprocess.run(suite.command("host","devices"), timeout=TIMEOUT, capture_output=True)
    require(denied.returncode != 0 and accounts.count["device/list"] == 1,
            "expired credentials were reused")
    login(suite.command("host","login"),accounts)
    suite.connected(suite.generation)
    require(suite.status("host")["generation"] > host_generation, "no fresh host generation")
    second = request(origin, 18080)
    suite.drain()
    wait_until(lambda: descriptors() <= before, "file descriptors retained across re-login")
    after = descriptors()
    require(origin.requests == [first, second] and len(binary.requests) == 1, "business data replayed")
    require(not accounts.errors and accounts.count[accounts.registration_op] == 1
            and accounts.count["login/by_qrcode"] == 2, "unexpected enrollment on recovery")
    suite.check_state("host")
    for p in (client,server,suite.client,suite.host):
        stop(p)
        require(p.returncode == 0, "unclean process exit")
    require(not list(suite.base.glob("*.status.*")), "status resources retained")
    for port in (18080,40512,39821):
        with socket.socket() as sock:
            sock.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)
            sock.bind((LO,port))
            sock.listen()
    return {"phase":"resume", "cold_login_requests":0, "online":True, "host_tty":False,
            "libraries":libs, "host_fd":[before,after], "relogin":True,
            "origin":origin.instance, "requests":origin.requests, "ports":[18080,8080],
            "reclaimed":True}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries",type=Path)
    parser.add_argument("phase",choices=["enroll","resume"])
    parser.add_argument("state",type=Path)
    parser.add_argument("--tunnel",type=Path,required=True)
    parser.add_argument("--expect-packaged-default",action="store_true")
    parser.add_argument("--issuer-fixture",type=Path)
    parser.add_argument("--contract",choices=["loopback","netease"],default="loopback")
    args = parser.parse_args()
    if args.issuer_fixture and not args.expect_packaged_default:
        parser.error("--issuer-fixture requires --expect-packaged-default")
    require(sys.platform == "linux" and os.geteuid() == 0 and Path("/.dockerenv").is_file()
            and {n for _, n in socket.if_nameindex()} == {"lo"}, "use disposable --network none containers")
    for key in list(os.environ):
        if key.startswith(("UU_", "TUNNEL_")) or key in ("DISPLAY","WAYLAND_DISPLAY",
                "XDG_RUNTIME_DIR","XDG_STATE_HOME","DBUS_SESSION_BUS_ADDRESS","SSH_AUTH_SOCK"):
            del os.environ[key]
    with tempfile.TemporaryDirectory(prefix="headless-",dir="/tmp") as name, \
            contextlib.ExitStack() as stack, \
            serve(http.server.ThreadingHTTPServer,8080,Origin) as origin, \
            serve(socketserver.ThreadingTCPServer,0,TrackedBinary) as binary:
        os.environ.update(HOME=name, TUNNEL_STATE_DIR=name + "/state", TUNNEL_ENV=name + "/unused")
        root = Path(name)
        suite = DirectRun(root,args.binaries,"direct",stack,args.tunnel.resolve())
        write_mapping_options(root,args.contract)
        suite.launch("fixture", [suite.bin / "examples/direct-fixture",root], b'"ready":true')
        accounts = Accounts(root,(root / "wss.url").read_text(),args.expect_packaged_default,True,
                            args.issuer_fixture,args.contract)
        accounts.port = 18443
        suite.accounts = accounts
        endpoint = accounts.start(stack)
        for role in ("host","client"):
            suite.config(role, None if args.expect_packaged_default else endpoint,
                         39821 if role == "host" else 0,binary.server_address[1])
        try:
            if args.phase == "enroll":
                result = enroll(suite, accounts, args.state)
            else:
                result = resume(suite, accounts, args.state, origin, binary)
        except Exception:
            print("HTTPS:", accounts.count, accounts.errors, file=sys.stderr)
            for key, path in suite.logs.items():
                print(key,Path(path).read_text()[-800:],file=sys.stderr)
            raise
    print(json.dumps({"passed":True, "packaged_default":args.expect_packaged_default,
                      "configless_login":bool(args.issuer_fixture), **result}))


if __name__ == "__main__":
    main()
