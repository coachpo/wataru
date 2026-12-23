//! 隔离测试专用：只在 IPv4 回环监听、分配中继；不属于 uu-client 或 uu-host。

use rcgen::{
    BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
};
use rustls::{ServerConfig as TlsConfig, pki_types::PrivateKeyDer};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    net::{TcpListener, UdpSocket},
    signal::unix::{SignalKind, signal},
};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use turn::{
    auth::StaticAuthHandler,
    relay::relay_static::RelayAddressGeneratorStatic,
    server::{
        Server,
        config::{ConnConfig, ServerConfig},
    },
    stream::stream_conn,
};
use webrtc_util::{Conn, vnet::net::Net};

const USER: &str = "fixture";
const PASSWORD: &str = "loopback-test-only";
const REALM: &str = "fixture.invalid";
const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;

type Channel = dyn Conn + Send + Sync;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn server(conn: Arc<Channel>) -> Result<Server> {
    let users = BTreeMap::from([(USER.to_owned(), PASSWORD.to_owned())]);
    let relay = RelayAddressGeneratorStatic {
        relay_address: LOOPBACK.into(),
        address: LOOPBACK.to_string(),
        net: Arc::new(Net::new(None)),
    };
    Ok(Server::new(ServerConfig {
        conn_configs: vec![ConnConfig {
            conn,
            relay_addr_generator: Box::new(relay),
        }],
        realm: REALM.to_owned(),
        auth_handler: Arc::new(StaticAuthHandler::new(users)?),
        channel_bind_timeout: Duration::ZERO,
        alloc_close_notify: None,
    })
    .await?)
}

fn tls(dir: &Path) -> Result<TlsAcceptor> {
    let ca_key = KeyPair::generate()?;
    let mut ca = CertificateParams::new(Vec::<String>::new())?;
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca = ca.self_signed(&ca_key)?;
    let leaf_key = KeyPair::generate()?;
    let mut leaf = CertificateParams::new(vec![LOOPBACK.to_string()])?;
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf = leaf.signed_by(&leaf_key, &ca, &ca_key)?;
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let config = TlsConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone(), ca.der().clone()],
            PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
        )?;
    fs::write(dir.join("turn-ca.pem"), ca.pem())?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

enum Listener {
    Udp(Server),
    Stream(TcpListener, Option<TlsAcceptor>),
}

impl Listener {
    async fn start(dir: &Path, mode: &str) -> Result<(Self, SocketAddr)> {
        fs::create_dir_all(dir)?;
        let (listener, addr, url) = match mode {
            "udp" => {
                let socket = UdpSocket::bind((LOOPBACK, 0)).await?;
                let addr = socket.local_addr()?;
                let server = server(Arc::new(socket)).await?;
                (
                    Self::Udp(server),
                    addr,
                    format!("turn:{addr}?transport=udp"),
                )
            }
            "tcp" | "tls" => {
                let tcp = TcpListener::bind((LOOPBACK, 0)).await?;
                let addr = tcp.local_addr()?;
                let tls = (mode == "tls").then(|| tls(dir)).transpose()?;
                let scheme = if tls.is_some() { "turns" } else { "turn" };
                (
                    Self::Stream(tcp, tls),
                    addr,
                    format!("{scheme}:{addr}?transport=tcp"),
                )
            }
            _ => return Err("usage: relay-fixture DIR udp|tcp|tls".into()),
        };
        let config = json!({
            "iceServers": [{"urls": [url], "username": USER, "credential": PASSWORD}],
            "force_relay": true,
        });
        fs::write(dir.join("ice.json"), serde_json::to_vec_pretty(&config)?)?;
        Ok((listener, addr))
    }

    async fn serve(self, stop: CancellationToken) -> Result<()> {
        match self {
            Self::Udp(server) => {
                stop.cancelled().await;
                server.close().await?;
            }
            Self::Stream(listener, tls) => {
                // 每条 TCP/TLS 连接使用独立 TURN 接收循环。读循环退出后不再持有 conn。
                let mut servers: Vec<(Weak<Channel>, Server)> = Vec::new();
                loop {
                    let (tcp, peer) = tokio::select! {
                        _ = stop.cancelled() => break,
                        next = listener.accept() => next?,
                    };
                    let local = tcp.local_addr()?;
                    tcp.set_nodelay(true)?;
                    let conn = if let Some(tls) = &tls {
                        let handshake =
                            tokio::time::timeout(Duration::from_secs(5), tls.accept(tcp));
                        tokio::select! {
                            _ = stop.cancelled() => break,
                            result = handshake => match result {
                                Ok(Ok(stream)) => stream_conn(stream, local, peer),
                                _ => continue,
                            }
                        }
                    } else {
                        stream_conn(tcp, local, peer)
                    };
                    servers.retain(|(conn, _)| conn.strong_count() > 0);
                    servers.push((Arc::downgrade(&conn), server(conn).await?));
                }
                for (_, server) in servers {
                    server.close().await?;
                }
            }
        }
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [dir, mode] = args.as_slice() else {
        return Err("usage: relay-fixture DIR udp|tcp|tls".into());
    };
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let (listener, addr) = Listener::start(Path::new(dir), mode).await?;
    let stop = CancellationToken::new();
    let serving = listener.serve(stop.clone());
    tokio::pin!(serving);
    println!("{}", json!({"ready":true, "mode":mode, "address":addr}));
    tokio::select! {
        _ = term.recv() => {},
        _ = interrupt.recv() => {},
        result = &mut serving => return result,
    }
    stop.cancel();
    serving.await
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{ClientConfig as TlsClient, RootCertStore, pki_types::ServerName};
    use tokio::{net::TcpStream, time::timeout};
    use tokio_rustls::TlsConnector;
    use turn::client::{Client, ClientConfig};

    fn connector(ca: &Path) -> Result<TlsConnector> {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let mut roots = RootCertStore::empty();
        let pem = fs::read(ca)?;
        for cert in rustls_pemfile::certs(&mut &pem[..]) {
            roots.add(cert?)?;
        }
        let config = TlsClient::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(TlsConnector::from(Arc::new(config)))
    }

    async fn exercise(mode: &str) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (listener, addr) = Listener::start(dir.path(), mode).await?;
        let stop = CancellationToken::new();
        let serving = tokio::spawn(listener.serve(stop.clone()));
        let conn: Arc<Channel> = match mode {
            "udp" => Arc::new(UdpSocket::bind((LOOPBACK, 0)).await?),
            "tcp" => {
                let tcp = TcpStream::connect(addr).await?;
                let local = tcp.local_addr()?;
                stream_conn(tcp, local, addr)
            }
            "tls" => {
                let tls = connector(&dir.path().join("turn-ca.pem"))?;
                // 错误名称必须失败，且握手失败不能阻塞后续正常的 TCP 接入。
                assert!(
                    tls.connect(
                        ServerName::try_from("wrong.invalid")?,
                        TcpStream::connect(addr).await?
                    )
                    .await
                    .is_err()
                );
                let tcp = TcpStream::connect(addr).await?;
                let local = tcp.local_addr()?;
                let tls = tls
                    .connect(ServerName::IpAddress(LOOPBACK.into()), tcp)
                    .await?;
                stream_conn(tls, local, addr)
            }
            _ => unreachable!(),
        };
        let ice: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("ice.json"))?)?;
        assert_eq!(ice["force_relay"], true);
        let conf = &ice["iceServers"][0];
        let local = conn.local_addr()?;
        let client = Client::new(ClientConfig {
            stun_serv_addr: addr.to_string(),
            turn_serv_addr: addr.to_string(),
            username: conf["username"].as_str().unwrap().to_owned(),
            password: conf["credential"].as_str().unwrap().to_owned(),
            realm: REALM.to_owned(),
            software: String::new(),
            rto_in_ms: 0,
            conn,
            vnet: None,
        })
        .await?;
        client.listen().await?;
        assert_eq!(client.send_binding_request().await?, local);
        let relay = client.allocate().await?;
        assert_eq!(relay.local_addr()?.ip(), LOOPBACK);
        let peer = UdpSocket::bind((LOOPBACK, 0)).await?;
        let payload = b"turn-roundtrip\0\xff";
        relay.send_to(payload, peer.local_addr()?).await?;
        let mut buf = [0; 128];
        let (n, src) = peer.recv_from(&mut buf).await?;
        assert_eq!(src, relay.local_addr()?);
        assert_eq!(&buf[..n], payload);
        peer.send_to(payload, src).await?;
        let (n, src) = relay.recv_from(&mut buf).await?;
        assert_eq!(src, peer.local_addr()?);
        assert_eq!(&buf[..n], payload);
        relay.close().await?;
        client.close().await?;
        stop.cancel();
        serving.await??;
        Ok(())
    }

    #[tokio::test]
    async fn binding_allocation_and_roundtrip() {
        for mode in ["udp", "tcp", "tls"] {
            timeout(Duration::from_secs(10), exercise(mode))
                .await
                .unwrap_or_else(|_| panic!("{mode}: timed out"))
                .unwrap_or_else(|error| panic!("{mode}: {error}"));
        }
    }
}
