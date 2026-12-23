//! 纯回环测试提供者，只有 client 与 host 两个合成设备，不访问真实 UU 服务。

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream, UnixListener, UnixStream},
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{Instant, interval, timeout},
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::{
            client::generate_key,
            server::{Request, Response},
        },
        http::{StatusCode, header::AUTHORIZATION},
    },
};
use uu_identity::Role;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub type Socket = WebSocketStream<TlsStream<TcpStream>>;

struct Partner {
    session: String,
    peer: mpsc::Sender<Message>,
}

struct Waiting {
    role: Role,
    inbox: mpsc::Sender<Message>,
    reply: oneshot::Sender<Partner>,
}

#[derive(Default)]
struct Lobby {
    authorized: HashSet<String>,
    grants: HashMap<String, (Role, Instant)>,
    waiting: Option<Waiting>,
    active_hosts: usize,
}

impl Lobby {
    fn respond(&mut self, req: Value, endpoint: &str, ice: &Value) -> Value {
        let Some(profile @ ("client" | "host")) = req["profile"].as_str() else {
            return json!({"code":403});
        };
        let action = req["action"].as_str().unwrap_or_default();
        if action == "login" {
            self.authorized.insert(profile.to_owned());
        }
        let authorized = self.authorized.contains(profile);
        let data = match action {
            "status" | "login" => {
                json!({"state":if authorized {"authorized"} else {"login_required"}})
            }
            _ if !authorized => return json!({"code":1120}),
            "devices" => json!([{"id":"host", "online":self.active_hosts != 0}]),
            "room" => {
                let role = match profile {
                    "host" if req["role"] == "host" && req["device"].is_null() => Role::Host,
                    "client" if req["role"] == "client" && req["device"] == "host" => Role::Client,
                    _ => return json!({"code":403}),
                };
                let grant = generate_key();
                let now = Instant::now();
                self.grants.retain(|_, (_, expiry)| *expiry > now);
                self.grants
                    .insert(grant.clone(), (role, now + Duration::from_secs(30)));
                json!({"token":grant, "signaling_server":endpoint, "ice":ice})
            }
            _ => return json!({"code":400}),
        };
        json!({"code":0, "data":data})
    }

    fn consume(&mut self, request: &Request) -> Option<Role> {
        let key = request
            .headers()
            .get(AUTHORIZATION)?
            .to_str()
            .ok()?
            .strip_prefix("Bearer ")?;
        let (role, expiry) = self.grants.remove(key)?;
        (expiry > Instant::now()).then_some(role)
    }

    fn join(&mut self, role: Role, inbox: mpsc::Sender<Message>) -> oneshot::Receiver<Partner> {
        let (reply, rx) = oneshot::channel();
        if let Some(waiting) = self.waiting.take()
            && waiting.role != role
        {
            let session = generate_key();
            let peer = waiting.inbox;
            if let Err(undelivered) = waiting.reply.send(Partner {
                session: session.clone(),
                peer: inbox,
            }) {
                self.waiting = Some(Waiting {
                    role,
                    inbox: undelivered.peer,
                    reply,
                });
            } else {
                let _ = reply.send(Partner { session, peer });
            }
        } else {
            self.waiting = Some(Waiting { role, inbox, reply });
        }
        rx
    }
}

type Shared = Arc<Mutex<Lobby>>;

pub struct Fixture {
    listener: TcpListener,
    provider: UnixListener,
    pub ca: PathBuf,
    pub socket: PathBuf,
    pub tls: TlsAcceptor,
    ice: Value,
    lobby: Shared,
}

impl Fixture {
    pub async fn bind(dir: &Path, ice: Value) -> Result<Self> {
        let ca = dir.join("ca.pem");
        let socket = dir.join("provider.sock");
        let provider = UnixListener::bind(&socket)?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![identity.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(identity.key_pair.serialize_der()).into(),
        )?;
        let mut file = tokio::fs::File::create_new(&ca).await?;
        file.write_all(identity.cert.pem().as_bytes()).await?;
        file.flush().await?;
        Ok(Self {
            listener,
            provider,
            ca,
            socket,
            tls: TlsAcceptor::from(Arc::new(config)),
            ice,
            lobby: Default::default(),
        })
    }

    pub async fn run(self) -> Result<()> {
        let endpoint = format!(
            "wss://{}/socket.io/?transport=websocket&EIO=4",
            self.listener.local_addr()?
        );
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                accepted = self.provider.accept() => {
                    let (stream, _) = accepted?;
                    let lobby = self.lobby.clone();
                    let endpoint = endpoint.clone();
                    let ice = self.ice.clone();
                    tasks.spawn(async move {
                        let _ = timeout(Duration::from_secs(10), request(stream, lobby, endpoint, ice)).await;
                    });
                }
                accepted = self.listener.accept() => {
                    let (stream, _) = accepted?;
                    let lobby = self.lobby.clone();
                    let tls = self.tls.clone();
                    tasks.spawn(async move {
                        let _ = control(stream, tls, lobby).await;
                    });
                }
                Some(result) = tasks.join_next() => result?,
            }
        }
    }
}

async fn request(
    mut stream: UnixStream,
    lobby: Shared,
    endpoint: String,
    ice: Value,
) -> Result<()> {
    let mut line = Vec::new();
    BufReader::new((&mut stream).take(8192))
        .read_until(b'\n', &mut line)
        .await?;
    let reply = lobby
        .lock()
        .unwrap()
        .respond(serde_json::from_slice(&line)?, &endpoint, &ice);
    let mut bytes = serde_json::to_vec(&reply)?;
    bytes.push(b'\n');
    stream.write_all(&bytes).await?;
    Ok(())
}

async fn control(stream: TcpStream, tls: TlsAcceptor, lobby: Shared) -> Result<()> {
    let mut role = None;
    let mut ws = timeout(Duration::from_secs(10), async {
        let stream = tls.accept(stream).await?;
        let mut ws = accept_hdr_async(stream, |req: &Request, response: Response| {
            role = lobby.lock().unwrap().consume(req);
            if role.is_none() {
                return Err(tokio_tungstenite::tungstenite::http::Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .body(None)
                    .unwrap());
            }
            Ok(response)
        })
        .await?;
        ws.send(Message::text(
            r#"0{"sid":"fixture","pingInterval":1000,"pingTimeout":5000}"#,
        ))
        .await?;
        if ws.next().await.transpose()? != Some(Message::text("40")) {
            return Err("missing namespace".into());
        }
        ws.send(Message::text(r#"40{"sid":"fixture"}"#)).await?;
        Result::Ok(ws)
    })
    .await??;
    let role = role.ok_or("fixture authorization required")?;
    if role == Role::Host {
        lobby.lock().unwrap().active_hosts += 1;
    }
    let result = forward(&mut ws, role, &lobby).await;
    if role == Role::Host {
        lobby.lock().unwrap().active_hosts -= 1;
    }
    result
}

async fn forward(ws: &mut Socket, role: Role, lobby: &Shared) -> Result<()> {
    let (to_me, mut incoming) = mpsc::channel(2);
    let mut pairing = lobby.lock().unwrap().join(role, to_me);
    let mut partner: Option<Partner> = None;
    let mut ping = interval(Duration::from_secs(1));
    let mut last_pong = Instant::now();
    loop {
        tokio::select! {
            _ = ping.tick() => {
                if last_pong.elapsed() > Duration::from_secs(6) { return Err("fixture lost heartbeat".into()) }
                ws.send(Message::text("2")).await?;
            }
            pair = &mut pairing, if partner.is_none() => {
                let pair = pair?;
                let event = json!(["paired", {"session":pair.session}]);
                ws.send(Message::text(format!("42{event}"))).await?;
                partner = Some(pair);
            }
            packet = ws.next() => match packet.transpose()? {
                Some(Message::Text(t)) if t.as_str() == "3" => last_pong = Instant::now(),
                Some(Message::Text(t)) if t.starts_with("42[") => {
                    let peer = partner.as_ref().ok_or("not paired")?;
                    peer.peer.try_send(Message::Text(t)).map_err(|_| "fixture peer not reading")?;
                }
                Some(Message::Ping(_)) => ws.flush().await?,
                _ => return Ok(()),
            },
            packet = incoming.recv(), if partner.is_some() => match packet {
                Some(msg) => ws.send(msg).await?,
                None => {
                    let event = json!(["released", {"session":partner.as_ref().unwrap().session}]);
                    ws.send(Message::text(format!("42{event}"))).await?;
                    return Ok(());
                }
            }
        }
    }
}
