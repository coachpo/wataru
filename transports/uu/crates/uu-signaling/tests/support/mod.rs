use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{io::AsyncWriteExt, net::TcpStream};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tokio_tungstenite::WebSocketStream;

pub type Socket = WebSocketStream<TlsStream<TcpStream>>;
pub struct Fixture {
    pub ca: PathBuf,
    pub tls: TlsAcceptor,
}

impl Fixture {
    pub async fn bind(dir: &Path) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let ca = dir.join("ca.pem");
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
            ca,
            tls: TlsAcceptor::from(Arc::new(config)),
        })
    }
}
