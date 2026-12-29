//! 配置与身份的保存、轮换和恢复。

use crate::support::{FIXTURES, User, mode};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
};

fn contents(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    let entries = fs::read_dir(directory).unwrap().map(Result::unwrap);
    entries.map(|entry| (entry.file_name().into_string().unwrap(), fs::read(entry.path()).unwrap())).collect()
}

fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<_> =
        fs::read_dir(directory).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

/// 公开夹具中的身份，对 localhost 有效。
fn fixture_identity(directory: &Path, certificate: &str, ca: Option<&str>) {
    fs::create_dir_all(directory).unwrap();
    let copy = |from: &str, to: &str| fs::copy(Path::new(FIXTURES).join(from), directory.join(to)).unwrap();
    copy(certificate, "server-chain.pem");
    copy("tls-server-key.pem", "server-key.pem");
    if let Some(ca) = ca {
        copy(ca, "ca.pem");
    }
    fs::write(directory.join("client.token"), "_jgluoPAuWfa9knrocl1d8UL95tDSN4u25CmhQnCAzU\n").unwrap();
}

#[tokio::test]
async fn the_first_setup_issues_a_private_identity() {
    let user = User::new();
    let output = user.setup(&["--name", "127.0.0.1", "--port", &user.port]).await;
    let config = user.config_file();
    let identity = config.with_file_name("identity");
    let token = identity.join("client.token");
    let expected = json!({
        "configFile": config, "address": "127.0.0.1", "port": user.port.parse::<u16>().unwrap(),
        "serverName": "127.0.0.1", "expires": output["expires"], "tokenFile": token,
        "caFile": identity.join("ca.pem"), "fingerprint": output["fingerprint"],
        "udp": false, "tun": false, "uu": false, "cloudflare": false,
    });
    assert_eq!(output.to_string(), expected.to_string());
    let expires = output["expires"].as_str().unwrap();
    assert!(expires.len() == 24 && expires.ends_with(".000Z"), "{expires}");
    let fingerprint = output["fingerprint"].as_str().unwrap().split(':').collect::<Vec<_>>();
    assert!(fingerprint.len() == 32 && fingerprint.iter().all(|byte| byte.len() == 2), "{fingerprint:?}");

    assert_eq!(names(config.parent().unwrap()), ["config.json", "identity"]);
    assert_eq!(names(&identity), ["ca.pem", "client.token", "server-chain.pem", "server-key.pem"]);
    for (path, expected) in [(config.parent().unwrap(), 0o700), (&identity, 0o700), (&config, 0o600), (&token, 0o600)] {
        assert_eq!(mode(path), expected, "{}", path.display());
    }
    let token = fs::read_to_string(token).unwrap();
    assert!(token.len() == 44 && token.ends_with('\n'));
    let saved = fs::read_to_string(config).unwrap();
    assert!(
        saved.starts_with("{\n  \"name\": \"127.0.0.1\",\n  \"identity\": ") && saved.ends_with("\n}\n"),
        "{saved}"
    );
}

#[tokio::test]
async fn a_rejected_setup_changes_nothing() {
    let user = User::configured(&["--udp"]).await;
    let config = user.config_file();
    let directory = config.parent().unwrap();
    let identity = directory.join("identity");
    let connector = user.home.join("empty.token");
    fs::write(&connector, "").unwrap();
    fs::hard_link(identity.join("server-key.pem"), user.home.join("linked")).unwrap();
    std::os::unix::fs::symlink(identity.join("client.token"), user.home.join("alias")).unwrap();
    fs::write(user.home.join("bad.toml"), "nonsense").unwrap();
    let before = (fs::read(&config).unwrap(), contents(&identity));
    for (options, reason) in [
        (&["--allow-target", "localhost:8080"][..], "--allow-target 只允许 TCP，不能启用 UDP 或 IP 隧道"),
        (&["--no-udp", "--allow-target", "localhost"], "--allow-target 需要主机:端口或 [IPv6]:端口"),
        (&["--name", "wrong.test"], "证书身份不符，请用 --name 指定证书的 DNS 名或 IP"),
        (&["--new-identity", "--name", "exit.test"], "证书身份不符，请用 --name 指定证书的 DNS 名或 IP"),
        (&["--new-identity", "--name", "test..tls"], "--name 需要有效的证书 DNS 名或 IP，国际化域名请使用 Punycode"),
        (&["--mtu", "1200"], "MTU 应为 1280 到 9000"),
        (&["--mtu=9001"], "MTU 应为 1280 到 9000"),
        (&["--port", "0"], "请指定监听 IP 和非零端口"),
        (&["--host", "localhost"], "请指定监听 IP 和非零端口"),
        (&["--connect-timeout", "abc"], "连接超时(毫秒)不合法: abc"),
        (&["--max-connections=-1"], "连接上限不合法: -1"),
        (&["--cloudflare"], "需要 --cloudflare-token FILE"),
        (&["--cloudflare-token", "empty.token"], "Cloudflare 连接器令牌文件为空或不是普通文件"),
        (&["--cloudflare-token", "."], "Cloudflare 连接器令牌文件为空或不是普通文件"),
        (&["--cloudflare-token", "alias"], "连接器不能使用隧道客户端凭据或出口私钥"),
        (&["--cloudflare-token", "linked"], "连接器不能使用隧道客户端凭据或出口私钥"),
        (&["--frobnicate"], "未知参数 --frobnicate"),
    ] {
        let output = user.run(&[&["setup"], options].concat()).await;
        assert_eq!(output.reason(), reason, "{options:?}");
        assert_eq!((fs::read(&config).unwrap(), contents(&identity)), before, "{options:?}");
        assert_eq!(names(directory), ["config.json", "identity"], "{options:?}");
    }
    let output = user.run(&["setup", "--uu-config", "bad.toml"]).await;
    let bad = user.home.join("bad.toml");
    assert!(output.stderr.contains(&format!("uu-host check-config --config {}", bad.display())), "{output:?}");
    let output = user.run(&["setup", "--cloudflare-token", "missing"]).await;
    let missing = user.home.join("missing");
    assert_eq!(output.reason(), format!("ENOENT: no such file or directory, access '{}'", missing.display()));
    assert_eq!((fs::read(&config).unwrap(), contents(&identity)), before);
}

#[tokio::test]
async fn a_failed_first_setup_leaves_no_identity() {
    let user = User::new();
    let directory = user.config_file().parent().unwrap().to_owned();
    // 签发工具只会生成 127.0.0.1 的证书，与默认名称不符。
    let output = user.run(&["setup"]).await;
    assert_eq!(output.reason(), "证书身份不符，请用 --name 指定证书的 DNS 名或 IP");
    assert_eq!(names(&directory), [""; 0]);
    let tool = user.root.join("lib/wataru-identity");
    fs::remove_file(&tool).unwrap();
    crate::support::script(&tool, "echo \"no entropy for $1\" >&2; exit 3\n");
    let output = user.run(&["setup", "--name", "127.0.0.1"]).await;
    let expected = format!("wataru: Command failed: {} 127.0.0.1\nno entropy for 127.0.0.1", tool.display());
    assert!(output.code == 1 && output.stderr.contains(&expected), "{output:?}");
    assert_eq!(names(&directory), [""; 0]);
}

#[tokio::test]
async fn existing_material_is_referenced_as_it_is() {
    let user = User::new();
    let identity = user.home.join("既有 identity");
    fixture_identity(&identity, "tls-server.pem", Some("tls-ca.pem"));
    let mut permissions = fs::metadata(&identity).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&identity, permissions).unwrap();
    let before = contents(&identity);
    // 相对路径以执行命令的目录为准，保存为规范的绝对路径。
    let output = user.setup(&["--identity", "./x/../既有 identity/", "--name", "localhost", "--host", "::"]).await;
    assert_eq!(output["tokenFile"], json!(identity.join("client.token")));
    // 与 openssl 对同一张公开证书的输出一致。
    assert_eq!(output["expires"], "2126-10-11T08:42:57.000Z");
    let fingerprint = "29:9A:8C:C3:4F:7C:6B:D9:E5:DC:03:71:E9:8A:F2:8E:7F:E7:B1:DF:29:29:07:AB:2E:13:A5:A1:FD:84:3E:17";
    assert_eq!(output["fingerprint"], fingerprint);
    let saved: Value = serde_json::from_slice(&fs::read(user.config_file()).unwrap()).unwrap();
    assert_eq!(saved["identity"], json!(identity));
    assert_eq!((contents(&identity), mode(&identity)), (before, 0o755));
    assert_eq!(names(user.config_file().parent().unwrap()), ["config.json"]);
    // 名称可以改成证书中的另一个，监听地址保持不变。
    let output = user.setup(&["--name", "::1"]).await;
    assert_eq!((&output["serverName"], &output["address"]), (&json!("::1"), &json!("::")));
}

#[tokio::test]
async fn the_certificate_must_be_trusted_the_way_clients_do() {
    let user = User::new();
    let identity = user.home.join("identity");
    let setup = async || user.run(&["setup", "--identity", "identity", "--name", "localhost"]).await;
    for (certificate, ca, reason) in [
        ("tls-server.pem", Some("tls-wrong-ca.pem"), "UNABLE_TO_VERIFY_LEAF_SIGNATURE"),
        ("tls-server.pem", None, "UNABLE_TO_VERIFY_LEAF_SIGNATURE"),
        ("tls-expired-server.pem", Some("tls-ca.pem"), "CERT_HAS_EXPIRED"),
    ] {
        let _ = fs::remove_dir_all(&identity);
        fixture_identity(&identity, certificate, ca);
        assert_eq!(setup().await.reason(), format!("客户端 TLS 信任校验失败：{reason}"));
    }
    fixture_identity(&identity, "tls-server.pem", Some("tls-ca.pem"));
    fs::write(identity.join("client.token"), "short\n").unwrap();
    assert_eq!(setup().await.reason(), "客户端凭据必须为 32 字节随机值的 base64url 编码（43 字符）");
    fs::remove_file(identity.join("client.token")).unwrap();
    let missing = identity.join("client.token");
    assert_eq!(setup().await.reason(), format!("ENOENT: no such file or directory, open '{}'", missing.display()));
    assert!(!user.config_file().exists());
}

#[tokio::test]
async fn an_identity_is_rotated_into_a_new_directory_and_can_be_restored() {
    let user = User::new();
    let first = user.setup(&["--name", "127.0.0.1", "--stall-timeout", "0300000"]).await;
    let identity = user.config_file().with_file_name("identity");
    let before = contents(&identity);
    let second = user.setup(&["--new-identity"]).await;
    assert_eq!(second["previousIdentity"], json!(identity));
    assert_ne!(second["fingerprint"], first["fingerprint"]);
    let token = PathBuf::from(second["tokenFile"].as_str().unwrap());
    let directory = token.parent().unwrap().file_name().unwrap().to_str().unwrap();
    assert!(directory.starts_with("identity-") && directory.len() == "identity-".len() + 36, "{directory}");
    assert_ne!(fs::read(&token).unwrap(), before["client.token"]);
    assert_eq!(contents(&identity), before);
    let restored = user.setup(&["--identity", identity.to_str().unwrap()]).await;
    assert_eq!(restored["fingerprint"], first["fingerprint"]);
    assert_eq!(restored.get("previousIdentity"), None);
    assert!(fs::read_to_string(user.config_file()).unwrap().contains("\"stall-timeout\": \"0300000\""));
}

#[tokio::test]
async fn an_identity_that_is_already_there_is_never_replaced() {
    let user = User::configured(&[]).await;
    let identity = user.config_file().with_file_name("identity");
    let before = contents(&identity);
    // 只丢了配置：沿用已有身份，不重新签发。
    fs::remove_file(user.config_file()).unwrap();
    user.setup(&["--name", "127.0.0.1"]).await;
    assert_eq!(contents(&identity), before);
    // 目录不完整也不补齐，由用户决定。
    fs::remove_file(user.config_file()).unwrap();
    fs::remove_file(identity.join("server-key.pem")).unwrap();
    assert!(user.run(&["setup", "--name", "127.0.0.1"]).await.reason().starts_with("ENOENT"));
    assert_eq!(names(&identity), ["ca.pem", "client.token", "server-chain.pem"]);
}

#[tokio::test]
async fn a_backup_is_restored_only_to_an_explicit_location() {
    let old = User::configured(&["--udp"]).await;
    let profile = old.manage(&["doctor"], 0).await["checks"]["server"].clone();
    let new = User::new();
    fs::create_dir_all(new.config_file().parent().unwrap()).unwrap();
    fs::copy(old.config_file(), new.config_file()).unwrap();
    let relocated = new.home.join("exit identity");
    fs::rename(old.config_file().with_file_name("identity"), &relocated).unwrap();
    let backup = fs::read(new.config_file()).unwrap();

    // 路径失效不能当作重新签发的理由。
    assert!(new.run(&["setup"]).await.reason().starts_with("ENOENT"));
    assert_eq!(fs::read(new.config_file()).unwrap(), backup);
    assert_eq!(names(new.config_file().parent().unwrap()), ["config.json"]);
    assert!(!old.config_file().with_file_name("identity").exists());

    let restored = new.setup(&["--identity", relocated.to_str().unwrap()]).await;
    for field in ["serverName", "fingerprint", "address", "port", "udp", "tun", "expires"] {
        assert_eq!(restored[field], profile[field], "{field}");
    }
    assert_eq!(restored["caFile"], json!(relocated.join("ca.pem")));
}

#[tokio::test]
async fn relative_user_directories_are_refused() {
    let user = User::new();
    for name in ["XDG_CONFIG_HOME", "XDG_STATE_HOME"] {
        let mut command = user.command(&["setup"]);
        command.env(name, "relative");
        assert_eq!(user.finish(command).await.reason(), "XDG 目录必须是绝对路径");
    }
    assert_eq!(fs::read_dir(&user.home).unwrap().count(), 0);
    // 未设置或为空时使用惯例位置。
    let mut command = user.command(&["setup", "--name", "127.0.0.1"]);
    command.env("XDG_CONFIG_HOME", "").env_remove("XDG_STATE_HOME");
    let output = user.finish(command).await.json();
    assert_eq!(output["configFile"], json!(user.home.join(".config/wataru/config.json")));
    let mut command = user.command(&["status"]);
    command.env_remove("HOME");
    assert_eq!(user.finish(command).await.reason(), "需要设置 HOME");
    let missing = fs::metadata(user.home.join("config")).unwrap_err();
    assert_eq!(missing.kind(), io::ErrorKind::NotFound);
}

#[tokio::test]
async fn non_utf8_config_home_cannot_overwrite_the_default_configuration() {
    let user = User::new();
    let mut setup = user.command(&["setup", "--name", "127.0.0.1"]);
    setup.env_remove("XDG_CONFIG_HOME");
    assert_eq!(user.finish(setup).await.code, 0);
    let config = user.home.join(".config/wataru/config.json");
    let before = fs::read_to_string(&config).unwrap();

    let mut edit = user.command(&["setup", "--udp"]);
    edit.env("XDG_CONFIG_HOME", user.home.join(OsStr::from_bytes(b"config-\xff")));
    let rejected = user.finish(edit).await;
    assert_eq!(fs::read_to_string(&config).unwrap(), before);
    assert_eq!(rejected.reason(), "XDG_CONFIG_HOME 必须是 UTF-8 路径");
}

#[tokio::test]
async fn non_utf8_state_home_cannot_stop_the_default_manager() {
    let user = User::configured(&[]).await;
    let default = |action: &str| {
        let mut command = user.command(&[action]);
        command.env_remove("XDG_STATE_HOME");
        command
    };
    let started = user.finish(default("start")).await.json();
    let mut stop = user.command(&["stop"]);
    stop.env("XDG_STATE_HOME", user.home.join(OsStr::from_bytes(b"state-\xff")));
    let rejected = user.finish(stop).await;
    let status = user.finish(default("status")).await;
    assert_eq!(user.finish(default("stop")).await.code, 0);
    assert!(started["manager"].is_number());
    assert_eq!(status.json()["manager"], started["manager"]);
    assert_eq!(status.code, 0);
    assert_eq!(rejected.reason(), "XDG_STATE_HOME 必须是 UTF-8 路径");
}
