//! 启动前检查。
//!
//! `setup` 提交之前、组件每次启动之前（包括自动重启）和 `doctor` 执行同一套：配置一旦保存就应当能启动，
//! 证书到期或文件被换掉之后也不能再启动。

use crate::{
    package::{Package, Role},
    settings::Settings,
    uu,
};
use rustix::fs::{Access, access};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use wataru_base::{
    Fault, Result,
    addr::is_ip,
    clock::iso,
    config::{read_file, valid_mtu},
};
use wataru_process::files::failed;
use wataru_roles::{
    cli::parse_port,
    config::Env,
    identity::{Files, check_trust},
    server::load,
};
use wataru_tls::{check_certificate_name, describe};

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
    let config = load(settings.server_args(package), &Env::default())?.expect("参数中没有 --help");
    let Files { cert, token, ca, .. } = settings.identity();
    let ca = Some(ca).filter(|file| file.exists());
    check_trust(&config.tls, name, ca.as_deref()).await.map_err(|fault| {
        if fault.is("ERR_TLS_CERT_ALTNAME_INVALID") {
            return Fault::plain("证书身份不符，请用 --name 指定证书的 DNS 名或 IP");
        }
        fault
    })?;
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
    check_certificate_name(name).map_err(|fault| Fault::plain(format!("--name {fault}")))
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
    let Files { key, token, .. } = settings.identity();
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
