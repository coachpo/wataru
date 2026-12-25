//! 启动前检查。
//!
//! `setup` 提交之前、组件每次启动之前（包括自动重启）和 `doctor` 执行同一套：配置一旦保存就应当能启动，
//! 证书到期或文件被换掉之后也不能再启动。

use crate::{
    files::failed,
    package::{Package, Role},
    settings::{Identity, Settings},
    uu,
};
use rustix::fs::{Access, access};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    fs,
    future::pending,
    io,
    net::Ipv4Addr,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::TcpListener, select};
use twinferry_base::{
    Abort, Fault, Result, Target,
    addr::is_ip,
    cli::parse_port,
    clock::iso,
    config::{Env, read_file},
    dial::Dial,
    resolve::Resolver,
};
use twinferry_server::Config;
use twinferry_tls::{ClientTls, ServerTls, TlsDial, Trust, describe};
use twinferry_tunnel::packet::valid_mtu;

const HANDSHAKE_LIMIT: Duration = Duration::from_secs(5);
/// 证书名称不符时的错误码。
const WRONG_NAME: &str = "ERR_TLS_CERT_ALTNAME_INVALID";

/// 通过检查的出口，也就是在客户端上配置它所需的内容。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub address: String,
    pub port: u16,
    pub server_name: String,
    /// 叶证书的到期时间。
    pub expires: String,
    pub token_file: PathBuf,
    /// 使用公开受信任的证书时没有。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    /// 叶证书的 SHA-256。
    pub fingerprint: String,
    pub udp: bool,
    pub tun: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtu: Option<Value>,
}

pub async fn check(package: &Package, settings: &Settings, role: Role) -> Result<Value> {
    match role {
        Role::Server => check_server(package, settings).await.map(|profile| json!(profile)),
        Role::Uu => {
            executable(&package.bin("uu-host"))?;
            uu::check_config(package, settings).await
        }
        Role::Cloudflare => check_connector(package, settings),
    }
}

pub async fn check_server(package: &Package, settings: &Settings) -> Result<Profile> {
    let (name, host) = (settings.text("name"), settings.text("host"));
    check_name(name)?;
    // 主机名在启动时可能解析到别的接口，只接受写明的地址。
    let port = if is_ip(host) { parse_port(&settings.number("port"), "监听端口")? } else { 0 };
    if port == 0 {
        return Err(Fault::plain("请指定监听 IP 和非零端口"));
    }
    if !Path::new(settings.text("identity")).is_absolute() {
        return Err(Fault::plain("请指定绝对身份目录"));
    }
    if !settings.number("mtu").parse().is_ok_and(valid_mtu) {
        return Err(Fault::plain("MTU 应为 1280 到 9000"));
    }
    // 调用者环境里的 TUNNEL_* 是出口的回退值，不能影响这里的结论。
    let config = Config::load(settings.server_args(package), &Env::default())?.expect("参数中没有 --help");
    let Identity { cert, token, ca, .. } = settings.identity();
    let ca = Some(ca).filter(|file| file.exists());
    check_trust(&config.tls, name, ca.as_deref()).await?;
    let leaf = describe(&read(&cert)?)?;
    let tun = settings.is_on("tun");
    Ok(Profile {
        address: host.to_owned(),
        port,
        server_name: name.to_owned(),
        expires: iso(leaf.expires),
        token_file: token,
        ca_file: ca,
        fingerprint: leaf.fingerprint,
        udp: settings.is_on("udp"),
        tun,
        mtu: tun.then(|| settings.value("mtu").clone()),
    })
}

/// 客户端用来核对出口的名称：IP，或可以写进证书的 ASCII 域名。
pub fn check_name(name: &str) -> Result<()> {
    if is_ip(name) && !name.contains('%') {
        return Ok(());
    }
    let label = |part: &str| {
        (1..=63).contains(&part.len())
            && part.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            && !part.starts_with('-')
            && !part.ends_with('-')
    };
    // 末段是数字的名称会被当成 IPv4 的另一种写法，不会按域名核对。
    let last = name.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
    let number = match last.strip_prefix("0x") {
        Some(digits) => digits.bytes().all(|byte| byte.is_ascii_hexdigit()),
        None => last.bytes().all(|byte| byte.is_ascii_digit()),
    };
    if name.len() > 253 || number || !name.split('.').all(label) {
        return Err(Fault::plain("--name 需要有效的证书 DNS 名或 IP，国际化域名请使用 Punycode"));
    }
    Ok(())
}

/// 证书与私钥匹配，不能证明分发给客户端的 CA 能验证这条链。用与客户端相同的策略在回环临时端口完成
/// 一次握手；不监听业务端口，不发送 AUTH 或 OPEN。
async fn check_trust(server: &ServerTls, name: &str, ca_file: Option<&Path>) -> Result<()> {
    let trust = match ca_file {
        Some(file) => Trust::from_pem(&read(file)?),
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
            return Fault::plain("证书身份不符，请用 --name 指定证书的 DNS 名或 IP");
        }
        let reason = if fault.code().is_empty() { &fault.message } else { fault.code() };
        Fault::plain(format!("客户端 TLS 信任校验失败：{reason}"))
    })
}

/// 不解析令牌内容，格式错误由连接器启动时自己报告。
fn check_connector(package: &Package, settings: &Settings) -> Result<Value> {
    executable(&package.bin("cloudflared"))?;
    let file = Path::new(settings.text("cloudflare-token"));
    if !file.is_absolute() {
        return Err(Fault::plain("需要 --cloudflare-token FILE"));
    }
    permitted(file, Access::READ_OK)?;
    let info = fs::metadata(file).map_err(failed("stat", file))?;
    if !info.is_file() || info.len() == 0 {
        return Err(Fault::plain("Cloudflare 连接器令牌文件为空或不是普通文件"));
    }
    // 按 inode 比较，符号链接和硬链接都算同一份。
    let Identity { key, token, .. } = settings.identity();
    for secret in [token, key] {
        let other = fs::metadata(&secret).map_err(failed("stat", &secret))?;
        if (other.dev(), other.ino()) == (info.dev(), info.ino()) {
            return Err(Fault::plain("连接器不能使用隧道客户端凭据或出口私钥"));
        }
    }
    Ok(json!({ "tokenFile": file, "readable": true }))
}

fn read(file: &Path) -> Result<Vec<u8>> {
    read_file(&file.to_string_lossy())
}

fn executable(file: &Path) -> Result<()> {
    permitted(file, Access::EXEC_OK)
}

fn permitted(file: &Path, wanted: Access) -> Result<()> {
    access(file, wanted).map_err(|error| failed("access", file)(io::Error::from(error)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_must_fit_in_a_certificate() {
        let long = format!("{}.test", "a".repeat(63));
        let longest = format!("{}b", format!("{}.", "a".repeat(62)).repeat(4));
        for name in [
            "exit.twinferry.test",
            "EXIT.Test",
            "localhost",
            "1.2.3.4",
            "::1",
            "::ffff:1.2.3.4",
            "a.1b",
            "foo.0x1g",
            "xn--mnchen-3ya.de",
            // 纯 ASCII 的 `xn--` 标签不解码校验，与客户端核对名称时一致。
            "xn--a.test",
            &long,
            &longest,
        ] {
            assert!(check_name(name).is_ok(), "{name}");
        }
        assert_eq!(longest.len(), 253);
        for name in [
            "",
            ".",
            "test.",
            "test..tls",
            "invalid.-test",
            "a-.test",
            "xn--",
            "a_b.test",
            "münchen.de",
            "*.test",
            "1.2.3",
            "01.02.03.04",
            "foo.123",
            "0x7f.1",
            "foo.0x",
            "foo.0X1F",
            "256",
            "fe80::1%eth0",
            &format!("a{long}"),
            &format!("{longest}b"),
        ] {
            assert!(check_name(name).unwrap_err().to_string().contains("DNS 名或 IP"), "{name}");
        }
    }
}
