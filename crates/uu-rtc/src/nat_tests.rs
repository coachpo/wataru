//! Two disjoint virtual LANs, a virtual WAN and a local STUN/TURN server.
//! No host sockets, public STUN defaults, system routes or privileged operations.
use super::*;
use std::collections::BTreeMap;
use tokio::sync::Mutex;
use turn::{
    auth::StaticAuthHandler,
    relay::relay_static::RelayAddressGeneratorStatic,
    server::{
        Server,
        config::{ConnConfig, ServerConfig},
    },
};
use webrtc_util::vnet::{
    nat::{EndpointDependencyType, NatType},
    net::{Net, NetConfig},
    router::{Nic, Router, RouterConfig},
};

type Gateway = Arc<Mutex<Router>>;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn attached(gateway: &Gateway, ip: &str) -> Result<Arc<Net>> {
    let net = Arc::new(Net::new(Some(NetConfig {
        static_ips: vec![ip.into()],
        ..Default::default()
    })));
    let nic = net.get_nic()?;
    gateway.lock().await.add_net(nic.clone()).await?;
    nic.lock().await.set_router(gateway.clone()).await?;
    Ok(net)
}

async fn lan(wan: &Gateway, octet: u8, behavior: EndpointDependencyType) -> Result<Arc<Net>> {
    let router = Arc::new(Mutex::new(Router::new(RouterConfig {
        static_ips: vec![format!("198.51.100.{octet}")],
        cidr: format!("10.0.{octet}.0/24"),
        nat_type: Some(NatType {
            mapping_behavior: behavior,
            filtering_behavior: behavior,
            ..Default::default()
        }),
        ..Default::default()
    })?));
    let net = attached(&router, &format!("10.0.{octet}.2")).await?;
    wan.lock().await.add_router(router.clone()).await?;
    router.lock().await.set_router(wan.clone()).await?;
    Ok(net)
}

async fn through_nat(behavior: EndpointDependencyType, expected: Route) -> Result<()> {
    let wan = Arc::new(Mutex::new(Router::new(RouterConfig {
        cidr: "0.0.0.0/0".into(),
        ..Default::default()
    })?));
    let service = attached(&wan, "192.0.2.1").await?;
    let a = lan(&wan, 1, behavior).await?;
    let b = lan(&wan, 2, behavior).await?;
    wan.lock().await.start().await?;
    let conn = service.bind("192.0.2.1:3478".parse()?).await?;
    let turn = Server::new(ServerConfig {
        conn_configs: vec![ConnConfig {
            conn,
            relay_addr_generator: Box::new(RelayAddressGeneratorStatic {
                relay_address: "192.0.2.1".parse()?,
                address: "0.0.0.0".into(),
                net: service,
            }),
        }],
        realm: "fixture.invalid".into(),
        auth_handler: Arc::new(StaticAuthHandler::new(BTreeMap::from([(
            "test".into(),
            "offline".into(),
        )]))?),
        channel_bind_timeout: Duration::ZERO,
        alloc_close_notify: None,
    })
    .await?;
    let stun = serde_json::json!({"urls":"stun:192.0.2.1:3478"});
    let relay =
        serde_json::json!({"urls":"turn:192.0.2.1:3478","username":"test","credential":"offline"});
    // Both endpoints can try direct candidates first. No relay-only override.
    let offer = serde_json::json!({"iceServers":[stun,relay],"force_relay":false});
    let answer = serde_json::json!({"iceServers":[stun],"force_relay":false});
    let mut client =
        Peer::with_network(Side::Client, Network::System, &offer, None, Some(a)).await?;
    let mut host = Peer::with_network(Side::Host, Network::System, &answer, None, Some(b)).await?;
    let outcome = timeout(Duration::from_secs(25), async {
        let (a, b) = tokio::try_join!(client.gather(), host.gather())?;
        for s in [&a.sdp, &b.sdp] {
            assert!(
                s.contains(" typ srflx"),
                "STUN did not discover a public address"
            );
        }
        assert!(a.sdp.contains(" typ relay"));
        let routes = tokio::try_join!(client.connect(b), host.connect(a))?;
        assert_eq!(routes, (expected, expected));
        let (send, outgoing) = mpsc::channel(1);
        let (reply, mut receive) = mpsc::channel(1);
        let (rx_hold, rx) = mpsc::channel(1);
        let (tx, tx_hold) = mpsc::channel(1);
        let stop = CancellationToken::new();
        let data = Frame {
            id: 1,
            kind: uu_wire::Kind::Data(bytes::Bytes::from_static(b"across NAT")),
        };
        send.send(data.clone()).await.unwrap();
        tokio::select! {
            result=client.drive(tx,outgoing,stop.clone())=>result?,
            result=host.drive(reply,rx,stop)=>result?,
            frame=receive.recv()=>{assert_eq!(frame,Some(data));return Ok::<_, Error>(())}
        }
        drop((rx_hold, tx_hold));
        Err(Error::Closed)
    })
    .await;
    let (a, b) = tokio::join!(client.close(), host.close());
    turn.close().await?;
    wan.lock().await.stop().await?;
    a?;
    b?;
    outcome??;
    Ok(())
}

#[tokio::test]
async fn endpoint_independent_nat_uses_stun_direct_path() -> Result<()> {
    through_nat(EndpointDependencyType::EndpointIndependent, Route::Direct).await
}

#[tokio::test]
async fn symmetric_nat_uses_turn_when_direct_checks_cannot_succeed() -> Result<()> {
    through_nat(
        EndpointDependencyType::EndpointAddrPortDependent,
        Route::Relay,
    )
    .await
}
