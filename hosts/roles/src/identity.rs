//! 出口的身份目录：文件布局、签发，以及能否被客户端信任的检查。
//!
//! 一个目录就是一套完整的身份，只整套更换，不在原地改写。私钥始终留在出口一侧，交给客户端的只有 CA 和凭据。

use std::{
    convert::Infallible,
    future::pending,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::TcpListener, select};
use wataru_base::{
    Abort, Fault, Result, Target,
    config::{HEARTBEAT, STALL, Token, read_file},
    dial::Dial,
    listener::local_host,
    resolve::Resolver,
};
use wataru_process::files::{create_dir, write_new};
use wataru_tls::{ClientTls, ExitIdentity, ServerTls, TlsDial, Trust};
use wataru_tunnel::{
    open::{Exit, Identity, open_packet},
    packet::{Grant, Request},
};

const HANDSHAKE_LIMIT: Duration = Duration::from_secs(5);
/// 证书名称不符时的错误码。
const WRONG_NAME: &str = "ERR_TLS_CERT_ALTNAME_INVALID";

/// 身份目录中的文件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Files {
    /// 叶证书在前，可附中间证书。
    pub cert: PathBuf,
    pub key: PathBuf,
    pub token: PathBuf,
    /// 使用公开受信任的证书时没有。
    pub ca: PathBuf,
}

impl Files {
    pub fn at(directory: &Path) -> Self {
        let file = |name| directory.join(name);
        Self {
            cert: file("server-chain.pem"),
            key: file("server-key.pem"),
            token: file("client.token"),
            ca: file("ca.pem"),
        }
    }

    /// 私有 CA 的位置。没有这个文件时客户端使用公共 CA。
    pub fn private_ca(&self) -> Option<&Path> {
        self.ca.exists().then_some(&self.ca)
    }
}

/// 在新目录中签发一套独立的 CA、证书和客户端凭据，都只有本用户可以读取。不覆盖已有文件。
pub fn issue(name: &str, directory: &Path) -> Result<Files> {
    let ExitIdentity { ca, certificate, key, token } = ExitIdentity::issue(name)?;
    let files = Files::at(directory);
    create_dir(directory)?;
    write_new(&files.ca, &ca)?;
    write_new(&files.cert, &certificate)?;
    write_new(&files.key, &key)?;
    write_new(&files.token, &token.to_file_text())?;
    Ok(files)
}

/// 证书与私钥匹配，不能证明分发给客户端的 CA 能验证这条链。用与客户端相同的策略在回环临时端口完成一次
/// 握手；不监听业务端口，不发送 AUTH 或 OPEN。名称不符时返回 `ERR_TLS_CERT_ALTNAME_INVALID`。
pub async fn check_trust(server: &ServerTls, name: &str, ca_file: Option<&Path>) -> Result<()> {
    let trust = match ca_file {
        Some(file) => Trust::from_pem(&read_file(&file.to_string_lossy())?),
        None => Trust::bundled(),
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let target = Target::new("127.0.0.1", listener.local_addr()?.port());
    let answer = async {
        if let Ok((stream, _)) = listener.accept().await {
            let _ = server.accept(stream).await;
        }
        pending::<Infallible>().await
    };
    let (tls, resolver, signal) = (ClientTls::new(&trust), Resolver::new(Duration::ZERO), Abort::new());
    let dial = Dial { target: &target, timeout: HANDSHAKE_LIMIT, resolver: &resolver, avoid: None, signal: &signal };
    let client = TlsDial { dial, name, tls: &tls, packet: false };
    let connected = select! {
        result = client.connect() => result,
        never = answer => match never {},
    };
    connected.map(drop).map_err(|fault| {
        if fault.is(WRONG_NAME) {
            return fault;
        }
        let reason = if fault.code().is_empty() { &fault.message } else { fault.code() };
        Fault::plain(format!("客户端 TLS 信任校验失败：{reason}"))
    })
}

/// 以客户端的身份连接正在运行的出口，完成 TLS、认证和能力协商，不访问任何业务目标。返回能力和对端地址。
///
/// `host` 是出口监听的地址，通配地址改经回环连接。
pub async fn probe(files: &Files, name: &str, host: &str, port: u16) -> Result<(Grant, SocketAddr)> {
    let ca = files.private_ca().map(Path::to_string_lossy);
    let exit = Exit {
        server: Target::new(local_host(host), port),
        resolver: Resolver::new(Duration::ZERO),
        identity: Identity::load(name, ca.as_deref(), Token::load(&files.token.to_string_lossy())?)?,
        avoid: None,
        connect: HANDSHAKE_LIMIT,
        heartbeat: HEARTBEAT,
        stall: STALL,
    };
    let (tunnel, grant) = open_packet(&exit, &Request::Probe, &Abort::new(), &|_| {}).await?;
    Ok((grant, tunnel.peer()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::MetadataExt};
    use wataru_server::{Config, Engine};

    struct Directory(PathBuf);

    impl Directory {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("wataru-identity-{name}-{}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tls(files: &Files) -> ServerTls {
        ServerTls::new(&fs::read(&files.cert).unwrap(), &fs::read(&files.key).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn an_issued_directory_is_private_complete_and_usable() {
        let directory = Directory::new("issued");
        let home = directory.0.join("identity");
        let files = issue("exit.test", &home).unwrap();
        assert_eq!(files, Files::at(&home));
        assert_eq!(fs::metadata(&home).unwrap().mode() & 0o777, 0o700);
        let mut names: Vec<_> = fs::read_dir(&home).unwrap().map(|entry| entry.unwrap()).collect();
        names.sort_by_key(|entry| entry.file_name());
        assert!(names.iter().all(|entry| entry.metadata().unwrap().mode() & 0o777 == 0o600));
        let names: Vec<_> = names.iter().map(|entry| entry.file_name().into_string().unwrap()).collect();
        assert_eq!(names, ["ca.pem", "client.token", "server-chain.pem", "server-key.pem"]);
        assert!(issue("exit.test", &home).is_err(), "已有的身份不能覆盖");

        let server = tls(&files);
        check_trust(&server, "exit.test", files.private_ca()).await.unwrap();
        assert!(check_trust(&server, "other.test", files.private_ca()).await.unwrap_err().is(WRONG_NAME));
        let fault = check_trust(&server, "exit.test", None).await.unwrap_err();
        assert!(fault.to_string().starts_with("客户端 TLS 信任校验失败："), "{fault}");
    }

    /// 出口仍在用旧凭据时，换过的文件通不过认证。
    #[tokio::test]
    async fn the_probe_speaks_for_a_client() {
        let directory = Directory::new("probe");
        let files = issue("exit.test", &directory.0.join("identity")).unwrap();
        let token = Token::load(files.token.to_str().unwrap()).unwrap();
        let engine = Engine::new(Config::new(token, tls(&files))).unwrap();
        let port = engine.start().await.unwrap().port();
        let (grant, peer) = probe(&files, "exit.test", "0.0.0.0", port).await.unwrap();
        assert_eq!((grant.capabilities.udp, grant.capabilities.ip, peer.port()), (false, false, port));
        fs::write(&files.token, Token::new([1; 32]).to_file_text()).unwrap();
        assert_eq!(probe(&files, "exit.test", "127.0.0.1", port).await.unwrap_err().code(), "ERR_TUNNEL_AUTH");
        engine.stop().await;
    }
}
