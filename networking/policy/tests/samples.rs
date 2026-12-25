//! 固定样本：主机规范化、区间运算、策略判定、路由投影和发行转换的输入与逐字期望。
//!
//! 错误与提示文本直接显示给用户，规则库文件要能与已发布的版本互读，改动语义时须连同样本一起审阅。

use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::read::GzDecoder;
use serde_json::{Value, json};
use std::io::Read;
use twinferry_base::Result;
use twinferry_policy::{
    Database, Policy, PolicyProfile, Request,
    address::{Range, cidrs, coalesce, contains, overlaps, parse_ip, parse_range, subtract},
    domains::{domain, normalize_host},
    source::{ASSETS, build_release},
};

fn load(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

/// 失败的样本只记错误文本。
fn outcome<T>(result: Result<T>, show: impl FnOnce(T) -> Value) -> Value {
    result.map_or_else(|fault| json!({ "error": fault.to_string() }), show)
}

fn items(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

fn texts(value: &Value) -> Vec<String> {
    items(value).iter().map(|item| item.as_str().unwrap().to_owned()).collect()
}

#[test]
fn hosts_normalize_to_the_expected_names() {
    for sample in items(&load(include_str!("samples/hosts.json"))) {
        let host = sample[0].as_str().unwrap();
        assert_eq!(outcome(normalize_host(host), Value::from), sample[1], "{host:?}");
        assert_eq!(outcome(domain(host), |name| json!(name)), sample[2], "{host:?}");
    }
}

#[test]
fn networks_and_set_operations_give_the_expected_prefixes() {
    let samples = load(include_str!("samples/addresses.json"));
    for sample in items(&samples["ranges"]) {
        let text = sample[0].as_str().unwrap();
        assert_eq!(outcome(parse_range(text), |range| json!(cidrs(&[range]))), sample[1], "{text:?}");
    }
    for sample in items(&samples["sets"]) {
        let set = |key: &str| {
            coalesce(texts(&sample[key]).iter().map(|text| parse_range(text).unwrap()).collect::<Vec<Range>>())
        };
        let (a, b) = (set("a"), set("b"));
        assert_eq!(json!(cidrs(&coalesce([&a[..], &b].concat()))), sample["union"], "{sample}");
        assert_eq!(json!(cidrs(&subtract(&a, &b))), sample["minus"], "{sample}");
        assert_eq!(json!(cidrs(&subtract(&b, &a))), sample["reverse"], "{sample}");
        assert_eq!((overlaps(&a, &b), overlaps(&b, &a)), (sample["overlaps"] == true, sample["overlaps"] == true));
        for (ip, inside) in sample["inside"].as_object().unwrap() {
            assert_eq!(contains(&a, parse_ip(ip).unwrap()), *inside, "{ip} {sample}");
        }
    }
}

#[test]
fn policies_decide_and_project_as_expected() {
    let samples = load(include_str!("samples/policies.json"));
    let databases: Vec<_> =
        items(&samples["databases"]).iter().map(|data| Database::parse(data.to_string().as_bytes()).unwrap()).collect();
    for sample in items(&samples["cases"]) {
        let profile: PolicyProfile = serde_json::from_value(sample["profile"].clone()).unwrap();
        let database = &databases[sample["database"].as_u64().unwrap() as usize];
        let actual = outcome(Policy::new(&profile, database), |policy| {
            let decide = |request: &Value| {
                let request = Request {
                    host: request["host"].as_str(),
                    ip: request["ip"].as_str(),
                    app: request["app"].as_str(),
                    component: request["component"] == true,
                };
                outcome(policy.decide(&request), |decision| json!(decision))
            };
            let project = |request: &Value| {
                let plan = policy.routes(&texts(&request["bypass"]), &texts(&request["tunnelDNS"]));
                outcome(
                    plan,
                    |plan| json!({ "included": plan.included, "excluded": plan.excluded, "unsupported": plan.unsupported }),
                )
            };
            json!({
                "conflicts": policy.conflicts(),
                "decisions": items(&sample["requests"]).iter().map(decide).collect::<Vec<_>>(),
                "routes": items(&sample["routes"]).iter().map(project).collect::<Vec<_>>(),
            })
        });
        assert_eq!(actual, sample["expected"], "{sample}");
    }
}

#[test]
fn releases_convert_to_the_expected_groups() {
    for sample in items(&load(include_str!("samples/releases.json"))) {
        let files = ASSETS.map(|name| STANDARD.decode(sample["files"][name].as_str().unwrap()).unwrap());
        let actual = outcome(build_release(&sample["metadata"], &files), |release| {
            let text = release.to_json();
            let data = load(&text);
            let mut groups = json!({});
            for (kind, region) in [("geosite", "cn"), ("geosite", "foreign"), ("geoip", "cn"), ("geoip", "foreign")] {
                let packed = STANDARD.decode(texts(&data[kind][region]).concat()).unwrap();
                let mut body = String::new();
                GzDecoder::new(&*packed).read_to_string(&mut body).unwrap();
                groups[format!("{kind}:{region}")] = body.into();
            }
            groups["install"] = outcome(Database::parse(text.as_bytes()), |database| database.version().into());
            groups
        });
        assert_eq!(actual, sample["expected"], "{sample}");
    }
}
