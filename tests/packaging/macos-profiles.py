"""不访问钥匙串和真实配置文件，只验证打包阶段对描述文件与产物的交叉检查。"""

from copy import deepcopy
from datetime import datetime
from pathlib import Path
import plistlib
import runpy
import ssl
import unittest


ROOT = Path(__file__).resolve().parents[2]
check_profile = runpy.run_path(str(ROOT / "packaging/macos/verify.py"))["check_profile"]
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
    identifier = "local.twinferry.app" + ("" if app else ".network")
    profile = {
        "Entitlements": deepcopy(signed), "TeamIdentifier": [TEAM],
        "ExpirationDate": datetime(2099, 1, 1), "ProvisionsAllDevices": True,
        "DeveloperCertificates": [OTHER, LEAF],
    }
    return dict(profile=profile, signed=signed, leaf=LEAF, identifier=identifier, team=TEAM, app=app)


class DistributionTests(unittest.TestCase):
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


if __name__ == "__main__":
    unittest.main()
