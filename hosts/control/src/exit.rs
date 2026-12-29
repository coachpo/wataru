//! 网络出口的操作：签发身份、预检、启动，以及启动后的认证核对。

use crate::{
    adapter::{Context, Request},
    preflight::field,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use wataru_base::{
    Abort, Fault, Result,
    addr::is_ip,
    clock::iso,
    config::{Token, read_file},
};
use wataru_roles::identity::{Files, check_trust, issue, probe};
use wataru_supervisor::{Exit, Work};
use wataru_tls::{ServerTls, check_certificate_name, describe};
use wataru_transports::cloudflare::{Connector, check_connector};

/// 控制台保存的出口设置。身份只以目录出现。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    /// 客户端用来核对出口的 DNS 名或 IP。
    server_name: String,
    listen_host: String,
    listen_port: u16,
    identity_dir: PathBuf,
    #[serde(default)]
    udp: bool,
    connector: Option<Connector>,
}

impl Context {
    pub async fn exit(&self, request: &Request, signal: &Abort) -> Result<Value> {
        match request.action.as_str() {
            // 只在新目录里签发，不改动已有的身份。
            "issue" => {
                let (name, directory) = (request.text("serverName"), PathBuf::from(request.text("directory")));
                check_certificate_name(name)?;
                if !directory.is_absolute() || directory.exists() {
                    return Err(Fault::new("ERR_CONFIG", "新身份需要一个还不存在的目录"));
                }
                let files = issue(name, &directory)?;
                material(&files)
            }
            "identity" => material(&Files::at(Path::new(request.text("directory")))),
            "preflight" => {
                self.verify_kernel(signal).await?;
                signal.attempt(Box::pin(preflight(&request.read("exit")?))).await
            }
            "start" => {
                self.verify_kernel(signal).await?;
                let settings: Settings = request.read("exit")?;
                signal.attempt(Box::pin(preflight(&settings))).await?;
                self.launch(request, Work::Server(settings.work()), signal).await
            }
            // 以客户端的身份连接正在运行的出口，核对 TLS、凭据和能力，不访问任何目标。
            "verify" => {
                let settings: Settings = request.read("exit")?;
                let files = Files::at(&settings.identity_dir);
                let check = probe(&files, &settings.server_name, &settings.listen_host, settings.listen_port);
                let (grant, peer) = signal.attempt(Box::pin(check)).await?;
                Ok(json!({"capabilities": grant.capabilities, "peer": peer.to_string()}))
            }
            _ => Err(Fault::plain("未知控制操作")),
        }
    }
}

impl Settings {
    fn work(self) -> Exit {
        let Files { cert, key, token, .. } = Files::at(&self.identity_dir);
        let path = |path: PathBuf| path.to_string_lossy().into_owned();
        let mut args: Vec<String> = [
            ("--host", self.listen_host),
            ("--port", self.listen_port.to_string()),
            ("--cert-file", path(cert)),
            ("--key-file", path(key)),
            ("--token-file", path(token)),
        ]
        .into_iter()
        .flat_map(|(flag, value)| [flag.to_owned(), value])
        .collect();
        if self.udp {
            args.extend(["--udp".to_owned(), "1".to_owned()]);
        }
        Exit { args, connector: self.connector }
    }
}

/// 启动前的检查：名称、监听、身份能否被客户端信任，以及连接器。返回可以交给客户端的内容。
async fn preflight(settings: &Settings) -> Result<Value> {
    let Settings { server_name, listen_host, listen_port, identity_dir, connector, .. } = settings;
    check_certificate_name(server_name)?;
    // 主机名在启动时可能解析到别的接口，只接受写明的地址。
    if !is_ip(listen_host) {
        return Err(field("listenHost", "请填写本机的监听 IP。"));
    }
    if *listen_port == 0 {
        return Err(field("listenPort", "请填写 1 至 65535 的监听端口。"));
    }
    let files = Files::at(identity_dir);
    let unusable = |fault: Fault| {
        let reason = if fault.message.is_empty() { fault.code().to_owned() } else { fault.to_string() };
        field("identity", format!("出口身份不能使用，请重新创建：{reason}"))
    };
    Token::load(&files.token.to_string_lossy()).map_err(unusable)?;
    let read = |path: &Path| read_file(&path.to_string_lossy());
    let tls = read(&files.cert).and_then(|cert| ServerTls::new(&cert, &read(&files.key)?)).map_err(unusable)?;
    check_trust(&tls, server_name, files.private_ca()).await.map_err(|fault| {
        if fault.is("ERR_TLS_CERT_ALTNAME_INVALID") {
            return field("serverName", "证书不是签发给这个名称的，请改回原来的名称，或者创建新的身份。");
        }
        unusable(fault)
    })?;
    if let Some(connector) = connector {
        // 按内容所在的文件比较，符号链接也算同一份。
        let same = |secret: &Path| {
            let resolve = |path: &Path| std::fs::canonicalize(path).ok();
            resolve(secret).is_some_and(|secret| resolve(Path::new(&connector.token_file)) == Some(secret))
        };
        if same(&files.token) || same(&files.key) {
            return Err(field("connectorToken", "连接器不能使用隧道客户端凭据或出口私钥。"));
        }
        check_connector(connector).await?;
    }
    material(&files)
}

/// 身份的到期时间、指纹和可以交给客户端的文件。不含私钥的位置。
fn material(files: &Files) -> Result<Value> {
    let leaf = describe(&read_file(&files.cert.to_string_lossy())?)?;
    Ok(json!({
        "expires": iso(leaf.expires), "fingerprint": leaf.fingerprint,
        "tokenFile": files.token, "caFile": files.private_ca(),
    }))
}
