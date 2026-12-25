use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::io::Write;
use std::process::{Command, Stdio};

fn invoke(request: Value) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rule-import"))
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(output.stdout.len() <= 32 * 1024 * 1024);
    serde_json::from_slice(&output.stdout).unwrap()
}

fn run(format: &str, behavior: &str, data: impl AsRef<[u8]>) -> Value {
    invoke(json!({"format":format,"behavior":behavior,"data":STANDARD.encode(data)}))
}

fn reject(value: Value) -> String {
    assert_eq!(value.as_object().unwrap().len(), 1);
    let error = value["error"].as_str().unwrap();
    assert!(!error.is_empty());
    assert!(!error.contains("never-report"));
    error.to_owned()
}

#[test]
fn config_uses_ordered_rules_and_never_adopts_nodes_or_fetch_settings() {
    let parsed = run(
        "yaml",
        "config",
        r#"
proxies:
  - {name: never-report, server: never-report, password: never-report}
proxy-groups:
  - name: 线路组
    type: fallback
    proxies: [never-report]
    url: https://never-report.test/
proxy-providers:
  nodes: {type: http, url: 'https://never-report.test/'}
dns: {enable: true, listen: 'never-report'}
rule-providers:
  file:
    type: file
    behavior: ipcidr
    format: mrs
    path: ../../never-report
  remote:
    type: http
    behavior: domain
    url: 'https://rules.example/payload'
    path: /never-report
    interval: 600
  local:
    type: inline
    behavior: classical
    payload:
      - DST-PORT,80/443/8000-8100
      - PROCESS-NAME,Web Helper
      - IP-CIDR,192.0.2.0/24,no-resolve
  unused:
    type: http
    behavior: domain
    url: https://never-report.test/
rules:
  - DOMAIN-KEYWORD,login,线路组
  - RULE-SET,remote,线路组
  - RULE-SET,file,REJECT,no-resolve
  - RULE-SET,local,线路组
  - MATCH,DIRECT
"#,
    );
    assert!(!parsed.to_string().contains("never-report"));
    assert_eq!(
        parsed["groups"],
        json!([{"name":"线路组","type":"fallback"}])
    );
    assert_eq!(parsed["policies"], json!(["线路组", "REJECT", "DIRECT"]));
    assert_eq!(
        parsed["providers"][0],
        json!({
            "name":"remote","url":"https://rules.example/payload","format":"yaml","behavior":"domain","interval":600
        })
    );
    assert_eq!(
        parsed["providers"][1],
        json!({"name":"file","format":"mrs","behavior":"ipcidr"})
    );
    let local = &parsed["providers"][2]["rules"];
    assert_eq!(local[0]["value"], "80/443/8000-8100");
    assert_eq!(local[1]["value"], "Web Helper");
    assert_eq!(local[2]["noResolve"], true);
    assert!(local[2].get("policy").is_none());
    let rules = &parsed["rules"];
    assert_eq!(rules[0]["type"], "DOMAIN-KEYWORD");
    assert_eq!(rules[1]["value"], "remote");
    assert_eq!(rules[2]["noResolve"], true);
    assert_eq!(rules[3]["value"], "local");
    assert_eq!(rules[4]["type"], "MATCH");
    assert_eq!(rules[4]["value"], "");
}

#[test]
fn payload_kinds_are_explicit_and_keep_source_positions() {
    let domains = run(
        "yaml",
        "domain",
        "\u{feff}payload:\n  - '+.site.test'\n  - .site.test\n  - '*.*.site.test'\n  - host.test",
    );
    assert_eq!(domains["rules"][0]["type"], "DOMAIN-SET");
    assert_eq!(domains["rules"][0]["value"], "+.site.test");
    assert_eq!(domains["rules"][1]["value"], ".site.test");
    assert_eq!(domains["rules"][2]["value"], "*.*.site.test");
    assert_eq!(domains["rules"][3]["value"], "host.test");
    assert_eq!(domains["rules"][3]["line"], 5);
    let addresses = run(
        "text",
        "ipcidr",
        "# comment\r\n\r\n192.0.2.3/32\r\n2001:db8::/32\r\n",
    );
    assert_eq!(addresses["rules"][0]["line"], 3);
    assert_eq!(addresses["rules"][1]["value"], "2001:db8::/32");
    let conditions = "DOMAIN,one.test\nDOMAIN-SUFFIX,two.test\nDOMAIN-KEYWORD,three\nDOMAIN-WILDCARD,*f?ur.test\nGEOIP,CN,no-resolve\nGEOSITE,foreign\nIP-CIDR6,2001:db8::/48\nSRC-PORT,1000-2000\nPROCESS-NAME-WILDCARD,Browser*\nNETWORK,tcp";
    let c = run("text", "classical", conditions);
    assert_eq!(c["rules"].as_array().unwrap().len(), 10);
    assert_eq!(c["rules"][4]["noResolve"], true);
    assert!(c["rules"][9].get("policy").is_none());
}

#[test]
fn rejects_malformed_unsupported_unmapped_or_ambiguous_without_partial_results() {
    for line in [
        "DOMAIN,site.test",
        "RULE-SET,missing,DIRECT",
        "MATCH",
        "MATCH,A,B",
        "MATCH,PASS",
        "MATCH,PASS-RULE",
        "MATCH,REJECT-DROP",
        "MATCH,COMPATIBLE",
        "IP-CIDR,192.0.2.4/33,A",
        "IP-CIDR,2001:db8::/129,A",
        "IP-CIDR,host,A",
        "DOMAIN,host,A,no-resolve",
        "GEOIP,cn,A,src",
        "GEOIP,cn,A,no-resolve,src",
        "PROCESS-PATH,/never-report,DIRECT",
        "PROCESS-NAME,,A",
        "DST-PORT,0,A",
        "SRC-PORT,8100-80,A",
        "DST-PORT,65536,A",
        "DST-PORT,80//90,A",
        "URL-REGEX,never-report,DIRECT",
        "MATCH,https://never-report.example/",
        "NETWORK,QUIC,A",
        "DOMAIN-SET,host,A",
        "AND,((DOMAIN,a),(DOMAIN,b)),A",
    ] {
        let input = format!("rules:\n  - DOMAIN,first.test,DIRECT\n  - {line}\n  - MATCH,REJECT");
        let err = reject(run("yaml", "config", input));
        assert!(err.contains("第 3 行"));
    }
    for line in [
        "MATCH",
        "RULE-SET,missing",
        "DOMAIN,never-report,A",
        "SUB-RULE,never-report",
    ] {
        reject(run("text", "classical", line));
    }
    for input in [
        "+.a..b",
        "x.*foo.test",
        "host,never-report",
        "https://never-report.test",
        ".",
    ] {
        reject(run("text", "domain", input));
    }
    reject(run("text", "config", "MATCH,REJECT"));
    reject(run(
        "yaml",
        "ipcidr",
        "payload: ['192.0.2.0/24,never-report']",
    ));
    reject(run("yaml", "config", "payload: [site.test]"));
    reject(run("yaml", "domain", "rules: [MATCH,REJECT]"));
    reject(run("mrs", "classical", b"never-report"));
}

#[test]
fn nested_authorization_and_yaml_structures_fail_closed() {
    for input in [
        "rules: ['MATCH,DIRECT']\nrules: ['MATCH,never-report']",
        "rules: &a ['MATCH,DIRECT']\na: *a",
        "rules: !!seq ['MATCH,never-report']",
        "rules: ['MATCH,DIRECT']\n---\nrules: ['MATCH,never-report']",
        "rules: ['MATCH,DIRECT']\nmore: {<<: {key: never-report}}",
        "rules: ['MATCH,DIRECT']\nproxy-groups: [{name: twice,type: select},{name: twice,type: select}]",
        "rules: ['MATCH,DIRECT']\nproxy-groups: [{name: DIRECT,type: select}]",
        "rules: ['MATCH,DIRECT']\ninvalid: [never-report",
    ] {
        reject(run("yaml", "config", input));
    }
    for fields in [
        "type: http, url: file:///never-report",
        "type: http, url: https://never-report@rules.test/",
        "type: http, url: https://example.test/, header: {Authorization: never-report}",
        "type: file, path: never-report, url: https://never-report.test/",
        "type: inline, payload: []",
        "type: inline, payload: ['RULE-SET,never-report']",
        "type: inline, format: mrs",
    ] {
        let input = format!(
            "rules: ['RULE-SET,demo,DIRECT']\nrule-providers:\n  demo: {{behavior: classical, {fields}}}"
        );
        reject(run("yaml", "config", input));
    }
    reject(invoke(
        json!({"format":"yaml","behavior":"config","data":"invalid!","path":"never-report"}),
    ));
    reject(run("yaml", "domain", b"\xff\x01"));
}

#[test]
fn budgets_limit_depth_expansion_and_menu_size() {
    let deep = format!(
        "rules: ['MATCH,DIRECT']\nkey: {}a{}",
        "[".repeat(128),
        "]".repeat(128)
    );
    reject(run("yaml", "config", deep));
    reject(run("text", "domain", "host.test\n".repeat(100_001)));
    let mut input = String::from("rules:\n");
    for i in 0..257 {
        input.push_str(&format!("- DOMAIN,host.test,p{i}\n"));
    }
    reject(run("yaml", "config", input));
    let mut groups = String::from("rule-providers:\n");
    let mut references = String::from("rules:\n");
    for i in 0..33 {
        groups.push_str(&format!("  r{i}: {{type: file, behavior: ipcidr}}\n"));
        references.push_str(&format!("  - RULE-SET,r{i},DIRECT\n"));
    }
    let excess = reject(run("yaml", "config", groups + &references));
    assert!(excess.contains("32"));
    reject(run("text", "domain", vec![b' '; 8 * 1024 * 1024 + 1]));
}
