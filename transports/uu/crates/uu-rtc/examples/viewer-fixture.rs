//! Pipe-only signaling for tests/answerer.py. No account or public ICE servers.
use bytes::Bytes;
use serde_json::json;
use std::fs::File;
use std::io::{self, Write};
use std::os::{fd::AsFd, unix::fs::FileTypeExt};
use std::time::Duration;
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;
use uu_rtc::{Error, Network, Route, Viewer};
use uu_wire::{Command, Frame, Key, Reason, Reply, Target};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn request(
    write: &mpsc::Sender<Frame<Command>>,
    read: &mut mpsc::Receiver<Frame<Reply>>,
    stream: u64,
    kind: Command,
    expected: Reply,
) -> Result<()> {
    let key = Key::mapping_v1(2, stream);
    write
        .send(Frame {
            key: key.clone(),
            kind,
        })
        .await
        .map_err(|_| Error::Closed)?;
    let frame = read.recv().await.ok_or(Error::Closed)?;
    assert!(frame.key == key);
    assert_eq!(frame.kind, expected);
    Ok(())
}

async fn exchange(viewer: &mut Viewer) -> Result<()> {
    let mut offer = viewer.offer().await?;
    while let Some(candidate) = offer.candidates.recv().await {
        offer.sdp.push_str(&format!("a=candidate:{candidate}\r\n"));
    }
    println!("{}", json!({"type":"offer", "sdp":offer.sdp}));
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let (answer, port, refused): (String, u16, u16) = serde_json::from_str(&line)?;
    let connected = viewer.connect(&answer).await;
    if std::env::args().nth(1).as_deref() == Some("--bad-fingerprint") {
        return match connected {
            Err(Error::Dtls) => Ok(()),
            other => Err(format!("expected DTLS rejection, got {other:?}").into()),
        };
    }
    assert_eq!(connected?, Route::Direct);

    let (write, outgoing) = mpsc::channel(1);
    let (incoming, mut read) = mpsc::channel(1);
    let target = |port| Target {
        host: "127.0.0.1".into(),
        port,
    };
    let mapping = async {
        request(
            &write,
            &mut read,
            3,
            Command::Syn(target(refused)),
            Reply::SynAck(Err(Reason::Refused)),
        )
        .await?;
        request(
            &write,
            &mut read,
            4,
            Command::Syn(target(port)),
            Reply::Malformed,
        )
        .await?;
        request(
            &write,
            &mut read,
            5,
            Command::SynWithCredit(target(port)),
            Reply::SynAck(Ok(())),
        )
        .await?;
        request(
            &write,
            &mut read,
            5,
            Command::Data(Bytes::from_static(b"ping")),
            Reply::Data(Bytes::from_static(b"pong")),
        )
        .await?;
        request(&write, &mut read, 5, Command::Fin, Reply::Fin).await
    };
    tokio::select! {
        result = viewer.drive(incoming, outgoing, CancellationToken::new()) => {
            result?;
            Err("viewer ended before the reply".into())
        }
        result = mapping => result,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    if !output.metadata()?.file_type().is_fifo() {
        return Err("run through tests/answerer.py".into());
    }
    let mut viewer = Viewer::new(Network::Loopback, &json!({"iceServers":[]}), None).await?;
    let result = timeout(Duration::from_secs(30), exchange(&mut viewer)).await;
    viewer.close().await?;
    result?
}
