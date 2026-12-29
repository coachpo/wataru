"""应用移到独立目录后，核对订阅解析、本地规则优先级与随包推荐规则。只用包内程序，不联网。由 macos.sh 调用。"""

import base64
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import uuid

HELPERS = Path(sys.argv[1])
CORE = HELPERS / "wataru-core"
DATABASE = Path(__file__).resolve().parents[2] / "core/resources/rules/database.json"


def call(*command, **request):
    result = subprocess.run(command, input=json.dumps(request) + "\n", stdout=subprocess.PIPE, text=True,
                            timeout=15, check=True)
    return json.loads(result.stdout)


def preview(config, host):
    return call(CORE, "local-tun", "--preview", config=config, host=host, port=443)


def subscriptions():
    """包内解析器的结果经显式映射生效，本地规则优先，范围之外拒绝。"""
    text = "rules:\n  - DOMAIN-SUFFIX,example.test,Transport\n  - MATCH,REJECT"
    compiled = call(CORE, "subscription", "parse", format="yaml", behavior="config",
                    data=base64.b64encode(text.encode()).decode())
    assert len(compiled["rules"]) == 2, compiled
    source, entry, path = str(uuid.uuid4()), str(uuid.uuid4()), Path("rules.json").resolve()
    path.write_text(json.dumps({"version": 1, "revision": str(uuid.uuid4()), "sources": [{
        "id": source, "rules": compiled["rules"], "providers": [], "allowResolve": False,
        "mapping": {"Transport": entry, "REJECT": "reject"},
    }]}))
    config = {
        "entries": [{"id": "primary", "port": 24001}, {"id": entry, "port": 24002}],
        "fakeIP": True, "domains": ["example.test", "other.test"], "defaultEntry": "primary",
        "subscriptionsPath": str(path), "requireSubscriptions": True,
    }
    mapped = preview(config, "sub.example.test")
    assert (mapped["sourceID"], mapped["entryID"]) == (source, entry), mapped
    assert preview(config, "other.test")["action"] == "reject"
    config["profile"] = {"mode": "proxy", "rules": [
        {"id": "manual", "type": "suffix", "value": "example.test", "action": "proxy", "endpointID": "primary"},
    ]}
    assert preview(config, "sub.example.test")["entryID"] == "primary"
    assert preview(config, "not-in-scope.test")["action"] == "reject"
    # 无效请求不得枚举用户进程，成品检查也不例外。
    assert call(HELPERS / "LocalTunOwner") == {}


def recommended():
    """首次启动没有缓存，直接使用随包离线库和生成的策略组，也不因此写出缓存。"""
    path = Path("recommended.json").resolve()
    assert not path.exists()
    status = call(CORE, "recommended", action="status", path=str(path))
    assert status["ok"] and status["bundled"] and status["count"] > 0 and status["version"], status
    assert status["digest"] == hashlib.sha256(DATABASE.read_bytes()).hexdigest()
    entry = str(uuid.uuid4())
    config = {
        "entries": [{"id": "primary", "port": 23001}, {"id": entry, "port": 23002}],
        "fakeIP": True, "domains": status["domains"], "defaultEntry": "primary",
        "groups": [{"id": "auto", "members": ["primary", entry], "mode": "auto"}],
        "recommended": {"enabled": True, "proxy": "group:auto", "stable": entry, "blockAds": False, "path": str(path)},
    }
    assert preview(config, "api.openai.com")["entryID"] == entry
    assert preview(config, "www.apple.com.cn")["action"] == "direct"
    assert preview(config, "github.com")["entryID"] == "primary"
    assert not path.exists()


subscriptions()
recommended()
print("包内订阅解析、规则映射、本地优先级、安全拒绝与离线推荐规则通过")
