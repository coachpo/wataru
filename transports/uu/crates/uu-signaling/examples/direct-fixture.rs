//! Browser-to-room adapter for tests/direct.py. No external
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
    let (cert, key) = if root.join("server.pem").exists() {
        let cert = fs::read(root.join("server.pem"))?;
        let key = fs::read(root.join("key.pem"))?;
        (
            rustls_pemfile::certs(&mut &cert[..])
                .next()
                .ok_or("no cert")??,
            rustls_pemfile::private_key(&mut &key[..])?.ok_or("no key")?,
        )
    } else {
        let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
        fs::write(root.join("ca.pem"), identity.cert.pem())?;
        fs::write(
            root.join("https-key.pem"),
            identity.key_pair.serialize_pem(),
        )?;
        (
            identity.cert.der().clone(),
            rustls::pki_types::PrivatePkcs8KeyDer::from(identity.key_pair.serialize_der()).into(),
        )
    };
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)?;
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

// The browser uses a separate, local plain WebSocket. The host sees only
// the authenticated Socket.IO room and a viewer's binary ConnectOptions.
async fn relay(
    host: &mut Socket,
    client: TcpStream,
    mut ice: Value,
    root: &Path,
    generation: u64,
) -> Result<()> {
    let mut browser = tokio_tungstenite::accept_async(client).await?;
    let ice_id = format!("ice-{generation}");
    let control = format!("tool-{generation}");
    ice["ice_id"] = json!(ice_id);
    ice["client_id"] = json!("viewer");
    ice["app_control_id"] = json!(control);
    ice["app_data"] = json!({"_placeholder":true,"num":0});
    host.send(Message::text(format!(
        "451-{}",
        json!(["be-controlled", ice])
    )))
    .await?;
    // Port mapping, capability fields and a version (no uu-wire serializer).
    host.send(Message::binary(
        b"\x04\x08\x09\x40\x04\x4a\x06viewer\x50\x01\x5a\x00\x62\x064.52.0".to_vec(),
    ))
    .await?;
    let mut ping = interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _=ping.tick()=>{
                host.send(Message::text("2")).await?;
            }
            packet=browser.next()=>{
                let Some(message)=packet.transpose()? else {break};
                if message.is_close(){break;}
                let mut data:Value=serde_json::from_str(message.to_text()?)?;
                if data["type"]=="expire" {
                    host.send(Message::text(r#"42["expired",{}]"#)).await?;
                    return Ok(());
                }
                if data["type"]=="leave" {break;}
                data["ice_id"]=json!(ice_id);
                data["app_control_id"]=json!(control);
                let body=json!(["soac",{"client_id":"viewer","data":data}]);
                host.send(Message::text(format!("42{body}"))).await?;
            }
            packet=host.next()=>{
                let Some(message)=packet.transpose()? else {return Ok(())};
                if message.is_close(){return Ok(());}
                let text=message.to_text()?;
                if text=="3" {continue;}
                if text=="41" {return Ok(());}
                let(id,body)=parse(text,"42")?;
                if body[0]=="refresh_reconnect_key" {
                    ack(host,&id,json!(["success",{"reconnect_key":"offline"}])).await?;
                    continue;
                }
                let data=&body[1]["data"];
                if body[0]!="soac"||body[1]["client_id"]!="viewer"||data["ice_id"]!=ice_id||data["app_control_id"]!=control {
                    return Err("unscoped answer".into());
                }
                if data["type"]=="answer" {
                    let sdp=data["sdp"].as_str().ok_or("missing answer")?;
                    if sdp.contains("x-uu-transport-cert") || !sdp.contains("a=max-message-size:262144") {
                        return Err("invalid webRTC answer".into());
                    }
                    fs::write(root.join(format!("answered-{generation}")),[])?;
                }
                browser.send(Message::text(data.to_string())).await?;
            }
        }
    }
    host.send(Message::text(format!(
        "42{}",
        json!(["released",{"client_id":"viewer","ice_id":ice_id}])
    )))
    .await?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let root = PathBuf::from(args.next().ok_or("usage: direct-fixture DIR [ICE_JSON]")?);
    let ice = match args.next() {
        Some(file) => serde_json::from_slice(&fs::read(file)?)?,
        None => json!({"iceServers":[],"force_relay":false}),
    };
    let tls = tls(&root)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let browser = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("wss://{}", listener.local_addr()?);
    println!(
        "{}",
        json!({"ready":true,"url":url,"browser":format!("ws://{}",browser.local_addr()?)})
    );
    for generation in 1.. {
        let mut host = connect(&listener, &tls, root.join("host.grant")).await?;
        publish(&mut host).await?;
        let online = root.join(format!("online-{generation}"));
        fs::write(&online, [])?;
        let mut ping = interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _=ping.tick()=>host.send(Message::text("2")).await?,
                // The daemon can be stopped while it is waiting for an
                // invitation, before a session exists to send a leave event.
                message=host.next()=>match message {
                    Some(Ok(Message::Text(t))) if t=="3"=>continue,
                    Some(Ok(Message::Text(t))) if t.starts_with("42")=>{
                        let (id,body)=parse(&t,"42")?;
                        if body[0]!="refresh_reconnect_key" {return Err("unexpected room event".into());}
                        ack(&mut host,&id,json!(["success",{"reconnect_key":"offline"}])).await?;
                    }
                    _=>break,
                },
                result=browser.accept()=>{
                    timeout(Duration::from_secs(120),relay(&mut host,result?.0,ice.clone(),&root,generation)).await??;
                    break;
                }
            }
        }
        fs::remove_file(online)?;
    }
    Ok(())
}
