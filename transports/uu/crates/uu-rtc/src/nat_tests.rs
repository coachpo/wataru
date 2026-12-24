//! Two disjoint virtual LANs, a virtual WAN and a local STUN/TURN server.
//! No host sockets, public STUN defaults, system routes or privileged operations.
use super::*;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::{sync::Mutex, time::timeout};
use turn::{
    auth::StaticAuthHandler,
    relay::relay_static::RelayAddressGeneratorStatic,
    server::{
        Server,
        config::{ConnConfig, ServerConfig},
    },
};
use webrtc_util::{
    Conn,
    vnet::{
        nat::{EndpointDependencyType, NatType},
        net::{Net, NetConfig},
        router::{Nic, Router, RouterConfig},
    },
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
    let client = ice::Ice::new(true, Network::System, &offer, None, Some(a)).await?;
    let host = ice::Ice::new(false, Network::System, &answer, None, Some(b)).await?;
    let outcome = timeout(Duration::from_secs(25), async {
        let mut left = client.gather()?;
        let mut right = host.gather()?;
        while left.recv().await.is_some() {}
        while right.recv().await.is_some() {}
        for (src, dst) in [(&client, &host), (&host, &client)] {
            let candidates = src.agent.get_local_candidates().await?;
            use webrtc_ice::candidate::CandidateType;
            assert!(
                candidates
                    .iter()
                    .any(|c| c.candidate_type() == CandidateType::ServerReflexive)
            );
            for c in candidates {
                let remote = session::parse_candidate(&c.marshal(), Network::System)?.unwrap();
                dst.submit(&remote)?;
                dst.submit(&remote)?;
            }
        }
        let (cu, cp) = client.agent.get_local_user_credentials().await;
        let (hu, hp) = host.agent.get_local_user_credentials().await;
        let (_a, rx1) = mpsc::channel(1);
        let (_b, rx2) = mpsc::channel(1);
        let (outgoing, incoming) = tokio::try_join!(
            client.agent.dial(rx1, hu, hp),
            host.agent.accept(rx2, cu, cp)
        )?;
        for endpoint in [&client, &host] {
            let selected = endpoint
                .agent
                .get_selected_candidate_pair()
                .ok_or(Error::NoRoute)?;
            assert_eq!(endpoint.selected(&selected)?, expected);
        }
        let payload = b"across NAT";
        outgoing.send(payload).await?;
        let mut buffer = [0; 512];
        let n = incoming.recv(&mut buffer).await?;
        assert_eq!(&buffer[..n], payload);
        Result::<()>::Ok(())
    })
    .await;
    let (a, b) = tokio::join!(client.agent.close(), host.agent.close());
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
