//! 一个嵌入代理内核的外部程序：在同一个进程里运行本地入口和两个出口，经真实连接收发，再全部释放。
//!
//! 只使用 `wataru-sdk`，身份在运行时签发，不读取任何配置文件。

use serde_json::json;
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    runtime::Handle,
};
use wataru_sdk::{
    Abort, Action, ClientEngine, ClientTls, Configuration, Database, ExitIdentity, Identity, Notice, Request, Result,
    RoutePolicy, Selection, ServerEngine, ServerTls, Settings, Standalone, Trust, server,
};

/// 一个出口：自己的身份、凭据和监听。
struct Exit {
    id: &'static str,
    engine: ServerEngine,
    address: SocketAddr,
    identity: Identity,
}

impl Exit {
    async fn start(id: &'static str) -> Result<Self> {
        let name = format!("{id}.test");
        let ExitIdentity { ca, certificate, key, token } = ExitIdentity::issue(&name)?;
        let tls = ServerTls::new(certificate.as_bytes(), key.as_bytes())?;
        let engine = ServerEngine::new(server::Config::new(token.clone(), tls))?;
        let address = engine.start().await?;
        // 只有这三项交给入口，私钥留在出口。
        let tls = ClientTls::new(&Trust::from_pem(ca.as_bytes()));
        Ok(Self { id, engine, address, identity: Identity { name: name.into(), tls, token } })
    }

    fn connections(&self) -> u64 {
        self.engine.snapshot().totals.connections
    }
}

/// 应答固定内容的站点，记下被访问的次数。
async fn site(visits: Arc<AtomicU64>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("回环可以监听");
    let port = listener.local_addr().expect("已监听").port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            visits.fetch_add(1, SeqCst);
            tokio::spawn(async move {
                let mut request = [0; 1024];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
            });
        }
    });
    port
}

/// 像普通应用一样经代理访问站点。
async fn visit(proxy: SocketAddr, port: u16) -> String {
    let mut stream = TcpStream::connect(proxy).await.expect("入口正在监听");
    let request = format!("GET http://localhost:{port}/ HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.expect("入口接收请求");
    let mut response = String::new();
    let read = stream.read_to_string(&mut response);
    tokio::time::timeout(Duration::from_secs(20), read).await.expect("应答没有超时").expect("应答完整");
    response
}

fn through(exit: &str) -> Selection {
    Selection { direct: false, endpoint_id: Some(exit.into()), ..Selection::default() }
}

#[tokio::main]
async fn main() -> Result<()> {
    let visits = Arc::new(AtomicU64::new(0));
    let port = site(visits.clone()).await;
    let idle = Handle::current().metrics().num_alive_tasks();

    // 出口和入口各自独立启动，没有出口也能运行入口。
    let local = ClientEngine::new(Standalone, Settings::new(on_any_port(Configuration::local())))?;
    let listening = local.start().await?;
    assert!(visit(listening.address, port).await.ends_with("ok"));
    local.stop().await;

    let (near, far) = (Exit::start("near").await?, Exit::start("far").await?);
    let routes = [&near, &far].map(|exit| {
        json!({
            "id": format!("{}-lan", exit.id), "endpointID": exit.id, "kind": "tcp",
            "dialHost": exit.address.ip(), "dialPort": exit.address.port(),
        })
    });
    let configuration = Configuration::parse(json!({
        "version": 2, "inbound": {"listenPort": 0}, "selection": {"direct": true},
        "endpoints": [{"id": "near", "serverName": "near.test"}, {"id": "far", "serverName": "far.test"}],
        "routes": routes, "policy": {"mode": "proxy"},
    }))?;
    let identities = [&near, &far].map(|exit| (exit.id.to_owned(), exit.identity.clone())).into();
    // 站点在回环上。按规则分流时本机地址总是直连，这里让它也跟随默认出口。
    let settings = Settings { identities, unfiltered: true, ..Settings::new(configuration) };
    let engine = ClientEngine::new(Standalone, settings)?;
    let mut events = engine.subscribe();
    let proxy = engine.start().await?.address;

    // 同一个监听先后走本机、两个出口，每次都核对别处没有收到。
    assert!(visit(proxy, port).await.ends_with("ok"));
    assert_eq!((near.connections(), far.connections()), (0, 0));
    for (exit, expected) in [("near", (1, 0)), ("far", (1, 1))] {
        engine.select(through(exit), &Abort::new()).await?;
        let preview = engine.preview(&Request { host: Some("site.test"), ..Request::default() })?;
        assert_eq!((preview.decision.action, preview.decision.endpoint_id.as_deref()), (Action::Proxy, Some(exit)));
        assert!(visit(proxy, port).await.ends_with("ok"));
        assert_eq!((near.connections(), far.connections()), expected);
    }
    assert_eq!(visits.load(SeqCst), 4);
    let snapshot = engine.snapshot();
    assert_eq!((snapshot.generation, snapshot.listening.map(|listening| listening.address)), (3, Some(proxy)));

    // 检查一条闲置线路不访问任何目标，也不改变默认出口。
    let checked = engine.check("near-lan", Vec::new(), &Abort::new(), Duration::from_secs(20)).await?;
    assert!(checked.health.is_some_and(|health| health.healthy));
    // 选择不存在的线路得到明确的错误，原来的出口照常使用。
    let missing = Selection { route_id: Some("gone".into()), policy: RoutePolicy::Locked, ..through("far") };
    assert_eq!(engine.select(missing, &Abort::new()).await.unwrap_err().code(), "ERR_CONFIG");
    assert!(visit(proxy, port).await.ends_with("ok"));
    assert_eq!((near.connections(), far.connections()), (1, 2));
    let mut applied = 0;
    while let Ok(Some(notice)) = tokio::time::timeout(Duration::from_millis(200), events.next()).await {
        if let Notice::Event(event) = notice {
            applied += u32::from(event["kind"] == "route.applied");
        }
    }
    assert_eq!(applied, 2);

    engine.stop().await;
    near.engine.stop().await;
    far.engine.stop().await;
    for address in [proxy, near.address, far.address] {
        // 返回时端口已经释放，可以立即重新监听。
        drop(TcpListener::bind(address).await.expect("端口已释放"));
    }
    drop((engine, near, far, local));
    tokio::time::timeout(Duration::from_secs(10), async {
        while Handle::current().metrics().num_alive_tasks() > idle {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("引擎释放之后没有遗留任务");
    println!("规则库 {}，入口和两个出口都已释放", Database::bundled().version());
    Ok(())
}

fn on_any_port(mut configuration: Configuration) -> Configuration {
    configuration.inbound.listen_port = 0;
    configuration
}
