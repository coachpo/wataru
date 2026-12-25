//! 以独立进程运行测试工具，与 Swift 测试的用法相同。

#![allow(dead_code, reason = "各测试文件只用到其中一部分")]

use base64::{Engine, engine::general_purpose::STANDARD};
use rustls::{ClientConfig, RootCertStore, crypto::aws_lc_rs, pki_types::CertificateDer};
use serde_json::Value;
use std::{
    env, fs, io,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader, Lines},
    net::TcpStream,
    process::{Child, ChildStdin, ChildStdout, Command},
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use twinferry_lab::{HOST, soon};

pub const LAB: &str = env!("CARGO_BIN_EXE_twinferry-lab");

/// 一个用例的临时目录，丢弃时删除。
pub struct Stage(PathBuf);

impl Stage {
    pub fn new() -> Self {
        static SERIAL: AtomicU32 = AtomicU32::new(0);
        let name = format!("tf lab-{}-{}", std::process::id(), SERIAL.fetch_add(1, Relaxed));
        let path = env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn read(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }

    /// 像 Swift 测试那样整体替换，读的一方不会看到写了一半的内容。
    pub fn script(&self, script: &Value) {
        let next = self.0.join("script.next");
        fs::write(&next, script.to_string()).unwrap();
        fs::rename(next, self.0.join("script.json")).unwrap();
    }

    /// 放一个可执行的脚本。由子进程写入：本进程同时派生别的进程时，会带走尚未关闭的可写描述符，使执行报
    /// `ETXTBSY`。
    pub fn program(&self, name: &str, script: &str) -> PathBuf {
        let path = self.0.join(name);
        let write = "printf %s \"$1\" > \"$0\" && chmod 755 \"$0\"";
        let status = std::process::Command::new("/bin/sh").args(["-c", write]).arg(&path).arg(script).status();
        assert!(status.unwrap().success());
        path
    }

    /// 以组件的名称启动替身，环境只有给出的变量。
    pub fn component(&self, name: &str) -> Command {
        let link = self.0.join(name);
        if !link.exists() {
            symlink(LAB, &link).unwrap();
        }
        let mut command = Command::new(link);
        command.env_clear().kill_on_drop(true);
        command
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 运行中的进程。
pub struct Running {
    child: Child,
    pub input: Option<ChildStdin>,
    output: Lines<BufReader<ChildStdout>>,
}

impl Running {
    pub fn start(command: &mut Command) -> Self {
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap()).lines();
        Self { input: child.stdin.take(), output, child }
    }

    pub fn pid(&self) -> u32 {
        self.child.id().unwrap()
    }

    /// 标准输出的下一行 JSON。
    pub async fn event(&mut self) -> Value {
        let line = soon(self.output.next_line()).await.unwrap().expect("进程提前结束");
        serde_json::from_str(&line).unwrap()
    }

    /// 等到退出，返回状态和标准错误。
    pub async fn ended(mut self) -> (ExitStatus, String) {
        let mut errors = String::new();
        soon(self.child.stderr.take().unwrap().read_to_string(&mut errors)).await.unwrap();
        (soon(self.child.wait()).await.unwrap(), errors)
    }
}

/// 对端公布的连接参数中的一项字节。
pub fn decode(settings: &Value, key: &str) -> Vec<u8> {
    STANDARD.decode(settings[key].as_str().unwrap()).unwrap()
}

/// 像扩展那样连接，只信任公布的证书。
pub async fn dial(settings: &Value) -> io::Result<TlsStream<TcpStream>> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(decode(settings, "certificate"))).unwrap();
    let mut config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"twinferry/local-2".to_vec()];
    let port = u16::try_from(settings["bridgePort"].as_u64().unwrap()).unwrap();
    let stream = TcpStream::connect((HOST, port)).await?;
    soon(TlsConnector::from(Arc::new(config)).connect(HOST.try_into().unwrap(), stream)).await
}
