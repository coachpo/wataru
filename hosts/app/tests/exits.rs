//! 同一台机器上的本地入口和网络出口：各有自己的身份、监听和进程，启停互不影响。

mod support;

use serde_json::{Value, json};
use std::{fs, io::ErrorKind, os::unix::fs::PermissionsExt};
use support::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use wataru_lab::{
    HOST,
    console::{Console, Scratch},
    soon,
    target::Tcp,
};

/// 与应用中的安排相同：出口有自己的状态目录、身份目录和适配器。
struct Exit {
    console: Console,
    name: String,
    port: u16,
    settings: Value,
    /// 可以交给客户端的内容。
    material: Value,
    scratch: Scratch,
}

impl Exit {
    async fn start(name: &str) -> Self {
        let scratch = Scratch::new();
        let mut console = Console::exit(CORE, &scratch.state());
        let (server, directory) = (format!("{name}.test"), scratch.path().join("identity"));
        let material = console.expect("issue", json!({"serverName": server, "directory": directory})).await;
        let port = TcpListener::bind((HOST, 0)).await.unwrap().local_addr().unwrap().port();
        let settings = json!({"serverName": server, "listenHost": HOST, "listenPort": port, "identityDir": directory});
        let mut exit = Self { console, name: name.into(), port, settings, material, scratch };
        exit.run().await;
        exit
    }

    async fn run(&mut self) -> Value {
        let start = json!({"routeID": "", "configRevision": "e1", "exit": self.settings});
        self.console.expect("start", start).await
    }

    async fn metrics(&mut self) -> Value {
        self.console.expect("snapshot", json!({})).await["metrics"].take()
    }

    /// 经它发起过的业务数。
    async fn served(&mut self) -> Value {
        self.metrics().await["totals"]["connections"].take()
    }

    fn endpoint(&self) -> Value {
        let Value::Object(material) = &self.material else { panic!("{}", self.material) };
        json!({
            "id": self.name, "serverName": self.settings["serverName"],
            "caFile": material["caFile"], "tokenFile": material["tokenFile"],
        })
    }

    fn route(&self) -> Value {
        json!({"id": self.name, "endpointID": self.name, "kind": "tcp", "dialHost": HOST, "dialPort": self.port})
    }

    async fn close(mut self) {
        self.console.stop().await;
        assert!(!self.scratch.state().join("server.pid").exists());
        self.console.close().await;
    }
}

/// 固定目标的入口，回环地址也交给出口访问。
fn config(scratch: &Scratch, exits: &[&Exit], target: &Tcp, selected: &str) -> Value {
    let changes = json!({
        "inbound": {"fixedTarget": format!("{HOST}:{}", target.port)},
        "endpoints": exits.iter().map(|exit| exit.endpoint()).collect::<Vec<_>>(),
        "routes": exits.iter().map(|exit| exit.route()).collect::<Vec<_>>(),
        "selection": {"routeID": selected, "policy": "locked"},
    });
    scratch.config(0, &changes)
}

async fn start(console: &mut Console, config: &Value, route: &str) -> Value {
    console.expect("start", json!({"routeID": route, "configRevision": "v1", "config": config})).await
}

async fn echo(stream: &mut TcpStream, bytes: &[u8; 4]) {
    let mut back = [0; 4];
    stream.write_all(bytes).await.unwrap();
    soon(stream.read_exact(&mut back)).await.unwrap();
    assert_eq!(&back, bytes);
}

fn port(live: &Value) -> u16 {
    live["boundPort"].as_u64().unwrap().try_into().unwrap()
}

/// 业务没有得到任何数据就结束。监听还在，入口接受之后才复位，机器繁忙时在建立连接的结果里就能看到。
async fn refused(entry: u16) {
    let mut stream = match TcpStream::connect((HOST, entry)).await {
        Ok(stream) => stream,
        Err(error) => return assert_eq!(error.kind(), ErrorKind::ConnectionReset),
    };
    let mut back = Vec::new();
    let ended = soon(stream.read_to_end(&mut back)).await;
    assert!(ended.is_err() || back.is_empty(), "{back:?}");
}

/// 这一代入口报告的失败原因。事件比连接的结局晚到，状态目录里还有之前各代的记录。
async fn reason(console: &mut Console, live: &Value) -> Value {
    soon(async {
        loop {
            let events = console.expect("snapshot", json!({})).await["events"].take();
            let own = |event: &&Value| event["runID"] == live["runID"] && event["kind"] == "tunnel.failed";
            if let Some(failed) = events.as_array().unwrap().iter().find(own) {
                return failed["code"].clone();
            }
        }
    })
    .await
}

#[tokio::test]
async fn this_machine_serves_an_entry_with_an_identity_of_its_own() {
    let (scratch, target) = (Scratch::new(), Tcp::echo().await);
    let mut exit = Exit::start("desk").await;
    let directory = exit.scratch.path().join("identity");

    // 交给客户端的内容不提到私钥，私钥只有本用户可以读取。已有的身份不会被改写。
    assert!(!exit.material.to_string().contains("key"), "{}", exit.material);
    let key = directory.join("server-key.pem");
    assert_eq!(fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);
    let before = fs::read(&key).unwrap();
    let again = exit.console.send("issue", json!({"serverName": "desk.test", "directory": directory})).await;
    assert_eq!((again["outcome"].as_str(), fs::read(&key).unwrap()), (Some("failed"), before));
    let verified = exit.console.expect("verify", json!({"exit": exit.settings})).await;
    assert_eq!(verified["capabilities"], json!({"udp": false, "ip": false}));
    assert_eq!((exit.served().await, target.accepted()), (json!(0), 0), "核对身份不访问目标");

    let mut console = Console::open(CORE, &scratch.state());
    let config = config(&scratch, &[&exit], &target, "desk");
    let live = start(&mut console, &config, "desk").await;
    let mut business = TcpStream::connect((HOST, port(&live))).await.unwrap();
    echo(&mut business, b"mac.").await;
    let metrics = exit.metrics().await;
    let active = metrics["active"].as_array().unwrap();
    assert_eq!((active.len(), &active[0]["target"]), (1, &json!(format!("{HOST}:{}", target.port))));
    assert_eq!((&metrics["totals"]["connections"], target.accepted()), (&json!(1), 1));

    // 停止入口不影响出口。
    console.stop().await;
    let after = exit.console.expect("snapshot", json!({})).await;
    assert_eq!(after["state"], "listening");
    let live = start(&mut console, &config, "desk").await;
    round_trip(port(&live), b"again").await;
    assert_eq!(exit.served().await, 2);

    // 停止出口也不影响入口。业务明确失败，不会改由本机连接目标。
    exit.console.stop().await;
    assert_eq!(console.expect("snapshot", json!({})).await["runID"], live["runID"]);
    refused(port(&live)).await;
    assert_eq!(target.accepted(), 2);
    exit.run().await;
    round_trip(port(&live), b"back").await;
    console.stop().await;
    console.close().await;
    exit.close().await;
}

/// 凭据或证书属于另一个出口时，在访问目标之前就被拒绝。
#[tokio::test]
async fn an_exit_serves_only_the_holders_of_its_own_identity() {
    let (scratch, target) = (Scratch::new(), Tcp::echo().await);
    let (mut desk, study) = (Exit::start("desk").await, Exit::start("study").await);
    let mut console = Console::open(CORE, &scratch.state());
    for (field, code) in [("tokenFile", "ERR_TUNNEL_AUTH"), ("caFile", "UNABLE_TO_VERIFY_LEAF_SIGNATURE")] {
        let mut config = config(&scratch, &[&desk], &target, "desk");
        config["configuration"]["endpoints"][0][field] = study.material[field].clone();
        let live = start(&mut console, &config, "desk").await;
        refused(port(&live)).await;
        assert_eq!(reason(&mut console, &live).await, code, "{field}");
        console.stop().await;
    }
    assert_eq!((desk.served().await, target.accepted()), (json!(0), 0));
    console.close().await;
    desk.close().await;
    study.close().await;
}

#[tokio::test]
async fn a_fixed_entry_moves_between_exits_without_a_restart() {
    let (scratch, target) = (Scratch::new(), Tcp::echo().await);
    let (mut desk, mut study) = (Exit::start("desk").await, Exit::start("study").await);
    let mut console = Console::open(CORE, &scratch.state());
    let config = |selected| config(&scratch, &[&desk, &study], &target, selected);
    let [near, far] = ["desk", "study"].map(config);
    let live = start(&mut console, &near, "desk").await;
    let mut old = TcpStream::connect((HOST, port(&live))).await.unwrap();
    echo(&mut old, b"desk").await;

    let apply = |config: &Value, route: &str, expected: &Value| json!({"config": config, "routeID": route, "configRevision": route, "expected": expected});
    let moved = console.expect("apply", apply(&far, "study", &live)).await;
    for kept in ["supervisorID", "runID", "childPID", "boundPort"] {
        assert_eq!(moved[kept], live[kept], "{kept}");
    }
    assert_eq!((&moved["routeID"], &moved["configRevision"]), (&json!("study"), &json!("study")));
    round_trip(port(&live), b"study").await;
    echo(&mut old, b"desk").await;
    assert_eq!((desk.served().await, study.served().await), (json!(1), json!(1)));

    // 固定目标始终由出口访问，不能改由本机连接。凭据不对的出口也换不过去。
    let mut local = near.clone();
    local["configuration"]["selection"]["direct"] = json!(true);
    let mut wrong = near.clone();
    wrong["configuration"]["endpoints"][0]["tokenFile"] = study.material["tokenFile"].clone();
    for (config, route, code) in [(&local, "", "ERR_CONFIG"), (&wrong, "desk", "ERR_TUNNEL_AUTH")] {
        let reply = console.send("apply", apply(config, route, &moved)).await;
        assert_eq!((&reply["outcome"], &reply["error"]["code"]), (&json!("failed"), &json!(code)), "{reply}");
    }
    let current = console.expect("snapshot", json!({})).await;
    assert_eq!((&current["routeID"], &current["generation"]), (&json!("study"), &moved["generation"]));
    round_trip(port(&live), b"study").await;
    echo(&mut old, b"desk").await;
    assert_eq!((desk.served().await, study.served().await), (json!(1), json!(2)));
    assert_eq!(target.accepted(), 3);
    console.stop().await;
    console.close().await;
    desk.close().await;
    study.close().await;
}
