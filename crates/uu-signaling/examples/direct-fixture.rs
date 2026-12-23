//! Single-pair WSS test peer for tests/direct.py. No account provider, external
//! credentials or connections. Ticket files are issued by the test HTTPS peer.
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{interval, timeout};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
        http::StatusCode,
    },
};

type Socket = WebSocketStream<TlsStream<TcpStream>>;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn tls(root: &Path) -> Result<TlsAcceptor> {
    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    // The test HTTP server uses the same ephemeral loopback identity.
    fs::write(root.join("ca.pem"), identity.cert.pem())?;
    fs::write(
        root.join("https-key.pem"),
        identity.key_pair.serialize_pem(),
    )?;
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(
        vec![identity.cert.der().clone()],
        rustls::pki_types::PrivatePkcs8KeyDer::from(identity.key_pair.serialize_der()).into(),
    )?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

async fn connect(listener: &TcpListener, tls: &TlsAcceptor, grant: PathBuf) -> Result<Socket> {
    let (stream, _) = listener.accept().await?;
    let expected = fs::read_to_string(&grant)?;
    let socket = tls.accept(stream).await?;
    let mut ws = accept_hdr_async(socket, |req: &Request, response: Response| {
        if req.uri().path() != "/socket.io/"
            || req.uri().query() != Some("transport=websocket&EIO=4")
            || req.headers().get("x-nrd-auth").map(|v| v.as_bytes()) != Some(expected.as_bytes())
        {
            return Err(tokio_tungstenite::tungstenite::http::Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .body(None)
                .unwrap());
        }
        Ok(response)
    })
    .await?;
    fs::remove_file(grant)?;
    // Exceed both the pairing deadline and every leave/expiry assertion.
    // A missed event must never look like recovery via heartbeat timeout.
    ws.send(Message::text(
        r#"0{"sid":"offline","pingInterval":1000,"pingTimeout":90000}"#,
    ))
    .await?;
    if ws.next().await.transpose()? != Some(Message::text("40")) {
        return Err("missing namespace request".into());
    }
    ws.send(Message::text(r#"40{"sid":"offline"}"#)).await?;
    Ok(ws)
}

fn parse(text: &str, prefix: &str) -> Result<(String, Value)> {
    let packet = text.strip_prefix(prefix).ok_or("wrong packet type")?;
    let (id, _) = packet.split_once('[').ok_or("missing event body")?;
    Ok((id.into(), serde_json::from_str(&packet[id.len()..])?))
}

async fn ack(ws: &mut Socket, id: &str, message: Value) -> Result<()> {
    id.parse::<u64>()?;
    ws.send(Message::text(format!("43{id}{message}"))).await?;
    Ok(())
}

async fn publish(socket: &mut Socket) -> Result<()> {
    let first = socket.next().await.ok_or("no room_info")??;
    let (id, body) = parse(first.to_text()?, "42")?;
    if body[0] != "room_info" {
        return Err("expected host online event".into());
    }
    ack(socket, &id, json!([{"room_id":"fixture","publisher":{}}])).await
}

async fn pair(
    host: &mut Socket,
    client: &mut Socket,
    mut ice: Value,
    ice_id: &str,
    expected_options: &[u8],
) -> Result<String> {
    let packet = client.next().await.ok_or("missing control event")??;
    let (id, body) = parse(packet.to_text()?, "451-")?;
    let control = body[1]["app_control_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("missing app control ID")?;
    let streamer: Value = serde_json::from_str(
        body[1]["streamer_data"]
            .as_str()
            .ok_or("missing capabilities")?,
    )?;
    if body[0] != "control"
        || body[1]["app_data"] != json!({"_placeholder": true, "num": 0})
        || streamer["control_id"] != control
    {
        return Err("wrong control request".into());
    }
    let attachment = client.next().await.ok_or("missing control attachment")??;
    // Independent wire sample from the harness (loopback: mapping, test
    // platform 92, device client, version 1.0.0). No production serializer is
    // used to calculate the expected fields.
    if !matches!(&attachment, Message::Binary(b) if b.as_ref() == expected_options) {
        return Err("wrong port mapping options".into());
    }
    ice["app_control_id"] = json!(control);
    ice["ice_id"] = json!(ice_id);
    ice["client_id"] = json!("peer-host");
    ack(client, &id, json!(["success", ice])).await?;
    ice["client_id"] = json!("peer-client");
    ice["app_data"] = body[1]["app_data"].clone();
    ice["streamer_data"] = body[1]["streamer_data"].clone();
    // Informational (text-only) notices do not authorize a tool session.
    host.send(Message::text(
        r#"42["be-controlled",{"ice_id":"notice-only"}]"#,
    ))
    .await?;
    let event = json!(["be-controlled", ice]);
    host.send(Message::text(format!("451-{event}"))).await?;
    host.send(attachment).await?;
    Ok(control.to_owned())
}

struct Pair<'a> {
    control: String,
    ice_id: &'a str,
    root: &'a Path,
    trickle_only: bool,
    pending_offer: Option<Message>,
}

impl Pair<'_> {
    fn leave(&self, peer: &str) -> Message {
        let body = json!(["leave", {
            "client_id":peer, "app_control_id":self.control, "ice_id":self.ice_id
        }]);
        Message::text(format!("42{body}"))
    }

    async fn route(
        &mut self,
        source: &mut Socket,
        destination: &mut Socket,
        packet: Message,
        from_host: bool,
    ) -> Result<()> {
        let text = packet.to_text()?;
        if text == "3" {
            return Ok(());
        }
        let (id, mut body) = parse(text, "42")?;
        if from_host && body[0] == "refresh_reconnect_key" {
            return ack(
                source,
                &id,
                json!(["success", {"reconnect_key":"offline-refresh"}]),
            )
            .await;
        }
        let (sender, recipient, description) = if from_host {
            ("peer-host", "peer-client", "answer")
        } else {
            ("peer-client", "peer-host", "offer")
        };
        let data = &body[1]["data"];
        if body[0] != "soac"
            || body[1]["client_id"] != recipient
            || data["ice_id"] != self.ice_id
            || data["app_control_id"] != self.control
        {
            return Err("unscoped signaling event".into());
        }
        let event = data["type"].as_str().ok_or("missing SOAC type")?.to_owned();
        if event == description {
            let sdp = data["sdp"].as_str().ok_or("missing SDP")?;
            if !sdp.contains("m=application ")
                || sdp.contains("m=audio ")
                || sdp.contains("m=video ")
            {
                return Err("expected a data-only session".into());
            }
            if self.trickle_only {
                let stripped: String = sdp
                    .lines()
                    .filter(|s| !s.starts_with("a=candidate:") && *s != "a=end-of-candidates")
                    .map(|s| format!("{s}\r\n"))
                    .collect();
                body[1]["data"]["sdp"] = json!(stripped);
            }
        } else if event != "candidate" || data["candidate"].is_null() {
            return Err("unexpected session message".into());
        }
        fs::write(self.root.join(format!("{sender}.{event}")), [])?;
        body[1]["client_id"] = json!(sender);
        let forwarded = Message::text(format!("42{body}"));
        // Hold only the offer. This makes an independent candidate arrive
        // before SDP at the host, but after SDP at the client.
        if self.trickle_only && event == "offer" {
            self.pending_offer = Some(forwarded);
            return Ok(());
        }
        destination.send(forwarded).await?;
        if !from_host
            && event == "candidate"
            && let Some(offer) = self.pending_offer.take()
        {
            destination.send(offer).await?;
            fs::write(self.root.join("early-offer-candidate"), [])?;
        }
        Ok(())
    }

    async fn relay(&mut self, host: &mut Socket, client: &mut Socket) -> Result<bool> {
        let mut ping = interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = ping.tick() => {
                    if self.root.join("expire-host").exists() {
                        fs::remove_file(self.root.join("expire-host"))?;
                        host.send(Message::text(r#"42["expired",{}]"#)).await?;
                        client.send(self.leave("peer-host")).await?;
                        return Ok(true);
                    }
                    if self.root.join("leave").exists() {
                        fs::remove_file(self.root.join("leave"))?;
                        host.send(self.leave("peer-client")).await?;
                        client.send(self.leave("peer-host")).await?;
                        return Ok(true);
                    }
                    host.send(Message::text("2")).await?;
                    client.send(Message::text("2")).await?;
                }
                packet = host.next() => match packet.transpose()? {
                    None | Some(Message::Close(_)) => return Ok(false),
                    Some(Message::Text(t)) if t == "41" => return Ok(false),
                    Some(p) => self.route(host, client, p, true).await?,
                },
                packet = client.next() => match packet.transpose()? {
                    None | Some(Message::Close(_)) => return Ok(false),
                    Some(Message::Text(t)) if t == "41" => return Ok(false),
                    Some(p) => self.route(client, host, p, false).await?,
                }
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let root = PathBuf::from(args.next().ok_or("usage: direct-fixture DIR [ICE_JSON]")?);
    let ice = match args.next() {
        Some(file) => serde_json::from_slice(&fs::read(file)?)?,
        None => json!({"iceServers":[], "force_relay":false}),
    };
    let tls = tls(&root)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("wss://{}", listener.local_addr()?);
    fs::write(root.join("wss.url"), &url)?;
    println!("{}", json!({"ready":true, "url":url}));
    let expected_options = match fs::read(root.join("mapping-options.bin")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            b"\x04\x08\x09\x40\x5c\x4a\x06client\x50\x01\x62\x051.0.0".to_vec()
        }
        Err(error) => return Err(error.into()),
    };
    let limit = Duration::from_secs(60);
    let mut previous = None;
    for generation in 1..=2 {
        let mut host = timeout(limit, connect(&listener, &tls, root.join("host.grant"))).await??;
        timeout(limit, publish(&mut host)).await??;
        fs::write(root.join(format!("online-{generation}")), [])?;
        let mut client =
            timeout(limit, connect(&listener, &tls, root.join("client.grant"))).await??;
        let ice_id = format!("fixture-{generation}");
        let control = timeout(
            limit,
            pair(
                &mut host,
                &mut client,
                ice.clone(),
                &ice_id,
                &expected_options,
            ),
        )
        .await??;
        if let Some((old, _)) = previous.take()
            && control == old
        {
            return Err("reused control after room departure".into());
        }
        let mut session = Pair {
            control,
            ice_id: &ice_id,
            root: &root,
            trickle_only: root.join("trickle-only").exists(),
            pending_offer: None,
        };
        let next = session.relay(&mut host, &mut client).await?;
        fs::remove_file(root.join(format!("online-{generation}")))?;
        // Explicit leave: retain both sockets so link loss cannot mask an
        // ignored event. A real link failure closes the other end immediately.
        previous = Some((session.control, next.then_some((host, client))));
    }
    Ok(())
}
