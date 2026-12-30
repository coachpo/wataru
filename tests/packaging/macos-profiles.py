"""用合成签名、控制回执和对端结果验证 macOS 验包检查，不访问钥匙串或真实配置。"""

import base64
from copy import deepcopy
from datetime import datetime
import errno
import http.client
import importlib.util
import os
from pathlib import Path
import plistlib
import runpy
import ssl
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[2]
verify = runpy.run_path(str(ROOT / "packaging/macos/verify.py"))
check_profile = verify["check_profile"]
TEAM = "TESTTEAM01"
PROVIDERS = "com.apple.developer.networking.networkextension"
INSTALL = "com.apple.developer.system-extension.install"
APP_ID = "com.apple.application-identifier"


def certificate(name):
    return ssl.PEM_cert_to_DER_cert((ROOT / "core/test/fixtures" / name).read_text())


LEAF = certificate("tls-server.pem")
OTHER = certificate("tls-ca.pem")


def pair(app=True):
    file = "App.entitlements" if app else "Network.entitlements"
    template = (ROOT / "apps/macos/Extensions" / file).read_text()
    signed = plistlib.loads(template.replace("TEAMID", TEAM).encode())
    identifier = "local.wataru.app" + ("" if app else ".network")
    profile = {
        "Entitlements": deepcopy(signed), "TeamIdentifier": [TEAM],
        "ExpirationDate": datetime(2099, 1, 1), "ProvisionsAllDevices": True,
        "DeveloperCertificates": [OTHER, LEAF],
    }
    return dict(profile=profile, signed=signed, leaf=LEAF, identifier=identifier, team=TEAM, app=app)


class DistributionTests(unittest.TestCase):
    def test_require_hardened_runtime_without_exceptions(self):
        identifier = "local.wataru.app.wataru-core"

        def inspect(flags, team="LOCALBUILD", claims=b""):
            details = f"Executable=/runtime/wataru-core\nIdentifier={identifier}\nRuntime Version=14.0.0\n"
            if flags:
                details += f"CodeDirectory v=20500 size=272 flags={flags} hashes=1+2 location=embedded\n"
            if team != "LOCALBUILD":
                details += f"TeamIdentifier={team}\nAuthority=Developer ID Application: Test\n"
            outputs = ["arm64", details, claims, "wataru-core:", "minos 14.0"]
            with mock.patch.object(subprocess, "check_output", side_effect=outputs):
                verify["inspect_binary"]("wataru-core", identifier, "arm64", team)

        inspect("0x10002(adhoc,runtime)")
        inspect("0x10000(runtime)", TEAM)
        for flags, team in (("0x10000(runtime)", "LOCALBUILD"), ("0x10002(adhoc,runtime)", TEAM)):
            with self.subTest(team=team), self.assertRaisesRegex(SystemExit, "临时签名"):
                inspect(flags, team)
        for flags, team in (("0x2(adhoc)", "LOCALBUILD"), ("0x0(none)", TEAM), (None, TEAM)):
            with self.subTest(flags=flags), self.assertRaisesRegex(SystemExit, "强化运行时"):
                inspect(flags, team)
        with self.assertRaisesRegex(SystemExit, "强化运行时"):
            inspect("0x10002(adhoc,runtime)", claims=plistlib.dumps({"com.apple.security.cs.allow-jit": True}))

    def test_bundled_uu_matches_application_and_release(self):
        version = (ROOT / "VERSION").read_text().strip()
        for application in ("service", "loopback"):
            uu = dict(name="uu-client", version=version, application=application)
            verify["check_uu"](uu, application)
            for change in (dict(version=version + "-dev"), dict(name="uu-host"), dict(application="other")):
                with self.subTest(application=application, change=change), self.assertRaises(SystemExit):
                    verify["check_uu"]({**uu, **change}, application)

    def test_preflight_requires_a_matching_reply_and_clean_adapter_exit(self):
        def preflight(request_id, finish):
            with tempfile.TemporaryDirectory() as work:
                adapter = Path(work) / "adapter"
                adapter.write_text(
                    "#!/bin/sh\n"
                    "read -r request || exit 2\n"
                    f"""echo '{{"requestID":"{request_id}","outcome":"succeeded"}}'\n"""
                    "if read -r extra; then exit 3; fi\n" + finish + "\n"
                )
                adapter.chmod(0o700)
                verify["preflight"](adapter, Path(work), work)

        preflight("verify", "exit 0")
        for request_id, finish in (("other", "exit 0"), ("verify", "exit 1"), ("verify", "kill -KILL $$")):
            with self.subTest(request_id=request_id, finish=finish), self.assertRaises(SystemExit):
                preflight(request_id, finish)

    def test_allowed_leaf_need_not_be_first_and_profile_may_allow_more(self):
        for app in (True, False):
            case = pair(app)
            case["profile"]["Entitlements"][PROVIDERS].append("extra")
            case["profile"] = plistlib.loads(plistlib.dumps(case["profile"]))
            check_profile(**case)

    def test_reject_stale_development_and_unrelated_profiles(self):
        for key, value in (
            ("ExpirationDate", datetime(2001, 2, 3)), ("ProvisionsAllDevices", False),
            ("DeveloperCertificates", [OTHER]), ("TeamIdentifier", ["OTHERTEAM1"]),
        ):
            for missing in (True, False):
                with self.subTest(key=key, missing=missing), self.assertRaises(SystemExit):
                    case = pair(False)
                    if missing:
                        del case["profile"][key]
                    else:
                        case["profile"][key] = value
                    check_profile(**case)

    def test_application_and_extension_profiles_cannot_swap(self):
        for app in (True, False):
            case = pair(app)
            case["profile"]["Entitlements"][APP_ID] = pair(not app)["signed"][APP_ID]
            with self.assertRaises(SystemExit):
                check_profile(**case)

    def test_install_must_be_claimed_and_allowed(self):
        for signer in (True, False):
            case = pair()
            source = case["signed"] if signer else case["profile"]["Entitlements"]
            source[INSTALL] = False
            with self.assertRaises(SystemExit):
                check_profile(**case)

    def test_each_provider_must_be_claimed_and_allowed(self):
        for name in ("packet-tunnel-provider", "app-proxy-provider", "dns-proxy"):
            for signer in (True, False):
                with self.subTest(name=name, signer=signer):
                    case = pair(False)
                    source = case["signed"] if signer else case["profile"]["Entitlements"]
                    source[PROVIDERS].remove(name + "-systemextension")
                    with self.assertRaises(SystemExit):
                        check_profile(**case)


class PackageTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        state = tempfile.TemporaryDirectory()
        cls.addClassCleanup(state.cleanup)
        spec = importlib.util.spec_from_file_location("macos", Path(__file__).with_name("macos.py"))
        cls.package = importlib.util.module_from_spec(spec)
        with mock.patch.object(sys, "argv", ["macos.py", "test-core"]), \
                mock.patch.dict(os.environ, TUNNEL_STATE_DIR=state.name):
            spec.loader.exec_module(cls.package)

    def test_bad_token_needs_explicit_rejection_and_successful_exit(self):
        def probe(code, output):
            replies = [subprocess.CompletedProcess(["peer"], code, output),
                       subprocess.CompletedProcess(["peer"], 0, "OK\n")]
            with mock.patch.object(subprocess, "run", side_effect=replies):
                self.package.probe_bridge({"token": base64.b64encode(bytes(32)).decode()})

        probe(0, "REJECTED\n")
        for code, output in ((-6, ""), (1, "REJECTED\n"), (0, ""), (0, "OK\n")):
            with self.subTest(code=code, output=output), self.assertRaises(AssertionError):
                probe(code, output)

    def test_bad_credential_needs_reset_after_connect_and_current_auth_failure(self):
        current = dict(state="listening", supervisorID="owner", runID="run", boundPort=1,
                       cursor={"supervisorID": "owner", "seq": 1})
        failed = dict(kind="tunnel.failed", supervisorID="owner", runID="run", protocol="TCP",
                      target="127.0.0.1:2", stage="AUTH", code="ERR_TUNNEL_AUTH")
        reset = ConnectionResetError(errno.ECONNRESET, "reset")

        def exercise(*, connect_error=None, read_error=reset, **change):
            def call(action, **fields):
                if action == "snapshot":
                    events = [{**failed, **change}] if fields.get("cursor") == current["cursor"] else []
                    return dict(current, gap=False, events=events)
                return dict(preflight={"routeID": "tcp"}, start=current, stop={"state": "absent"})[action]

            with mock.patch.object(self.package, "call", call), \
                    mock.patch("socket.create_connection", side_effect=connect_error), \
                    mock.patch.object(http.client.HTTPConnection, "getresponse", side_effect=read_error):
                self.package.exercise(3, 2, Path("temporary.token"), "denied")

        exercise()
        for error in (ConnectionRefusedError(), reset):
            with self.subTest(connect=error), self.assertRaises(type(error)):
                exercise(connect_error=error)
        for change in (dict(read_error=http.client.RemoteDisconnected()), dict(runID="previous"),
                       dict(supervisorID="previous"), dict(stage="TCP/TLS"), dict(code="ECONNRESET"),
                       dict(target="127.0.0.1:4"), dict(protocol="HTTP"), dict(kind="tunnel.opened")):
            with self.subTest(change=change), self.assertRaises(AssertionError):
                exercise(**change)


if __name__ == "__main__":
    unittest.main()
