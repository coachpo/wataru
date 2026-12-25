//! 出口配置 `config.json`。

use crate::package::{Package, Role};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use twinferry_base::{Fault, Result, config::read_file};
use twinferry_tunnel::packet::DEFAULT_MTU;

/// 只由出口解释的参数，按用户输入的原文保存，与出口的命令行选项同名。
const LIMITS: [&str; 5] = ["connect-timeout", "heartbeat-timeout", "stall-timeout", "max-connections", "dns-ttl"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    /// 在配置中是数字，在命令行上仍是文本。
    Number,
    Switch,
}

/// 配置项的类型。键同时是 `setup` 的选项名。
pub fn kind(key: &str) -> Option<Kind> {
    match key {
        "name" | "identity" | "host" | "allow-target" | "uu-config" | "cloudflare-token" => Some(Kind::Text),
        "port" | "mtu" => Some(Kind::Number),
        "uu" | "cloudflare" | "udp" | "tun" => Some(Kind::Switch),
        key => LIMITS.contains(&key).then_some(Kind::Text),
    }
}

/// 配置内容，保持文件中的键次序。
///
/// 键集合和类型是与旧版本共用的封闭格式：旧版本遇到未知键或别的类型会拒绝启动，回退后就无法使用。
/// 新设置只能放到别的文件里。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings(Map<String, Value>);

/// 身份目录中的文件。
pub struct Identity {
    /// 叶证书在前，可附中间证书。
    pub cert: PathBuf,
    pub key: PathBuf,
    pub token: PathBuf,
    /// 使用公开受信任的证书时没有。
    pub ca: PathBuf,
}

impl Identity {
    pub fn at(directory: &Path) -> Self {
        let file = |name| directory.join(name);
        Self {
            cert: file("server-chain.pem"),
            key: file("server-key.pem"),
            token: file("client.token"),
            ca: file("ca.pem"),
        }
    }
}

impl Settings {
    pub fn defaults(package: &Package) -> Self {
        let defaults = json!({
            "name": "exit.twinferry.test", "identity": package.config_dir.join("identity"),
            "host": "127.0.0.1", "port": 57723, "udp": false, "tun": false, "mtu": DEFAULT_MTU, "uu": false,
        });
        match defaults {
            Value::Object(map) => Self(map),
            _ => unreachable!("字面量是对象"),
        }
    }

    /// 尚未配置时返回 `None`。只核对键和类型，取值由启动前检查判断。
    pub fn read(package: &Package) -> Result<Option<Self>> {
        let file = package.config_file();
        if !file.exists() {
            return Ok(None);
        }
        let content = read_file(&file.to_string_lossy())?;
        let map: Map<String, Value> = serde_json::from_slice(&content)
            .map_err(|error| Fault::plain(format!("配置文件格式错误 {}：{error}", file.display())))?;
        for (key, value) in &map {
            let matched = match kind(key).ok_or_else(|| Fault::plain(format!("未知配置项：{key}")))? {
                Kind::Text => value.is_string(),
                Kind::Number => value.is_number(),
                Kind::Switch => value.is_boolean(),
            };
            if !matched {
                return Err(Fault::plain(format!("配置项类型不正确：{key}")));
            }
        }
        if let Some(key) = Self::defaults(package).0.keys().find(|key| !map.contains_key(*key)) {
            return Err(Fault::plain(format!("配置缺失：{key}")));
        }
        Ok(Some(Self(map)))
    }

    pub fn load(package: &Package) -> Result<Self> {
        Self::read(package)?.ok_or_else(|| Fault::plain("请先运行 twinferry setup"))
    }

    pub fn value(&self, key: &str) -> &Value {
        self.0.get(key).unwrap_or(&Value::Null)
    }

    /// 没有该项时为空串。
    pub fn text(&self, key: &str) -> &str {
        self.value(key).as_str().unwrap_or_default()
    }

    pub fn is_on(&self, key: &str) -> bool {
        self.value(key) == true
    }

    /// 数字项的十进制写法。手写的小数保留原值，由检查说明它不合法。
    pub fn number(&self, key: &str) -> String {
        self.value(key).as_f64().map(|number| number.to_string()).unwrap_or_default()
    }

    /// 已有的键保持原位，新键排在最后。
    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.0.insert(key.to_owned(), value.into());
    }

    pub fn remove(&mut self, key: &str) {
        self.0.shift_remove(key);
    }

    /// 用 `other` 中的各项覆盖。
    pub fn merge(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    pub fn contains(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    pub fn to_file_text(&self) -> String {
        format!("{:#}\n", Value::Object(self.0.clone()))
    }

    pub fn enabled(&self, role: Role) -> bool {
        role == Role::Server || self.is_on(role.name())
    }

    pub fn identity(&self) -> Identity {
        Identity::at(Path::new(self.text("identity")))
    }

    /// 出口的命令行。凭据和私钥只以文件路径出现。
    pub fn server_args(&self, package: &Package) -> Vec<String> {
        let Identity { cert, key, token, .. } = self.identity();
        let path = |path: PathBuf| path.to_string_lossy().into_owned();
        let mut args: Vec<String> = Vec::new();
        let mut add = |name: &str, value: String| args.extend([format!("--{name}"), value]);
        add("host", self.text("host").to_owned());
        add("port", self.number("port"));
        add("cert-file", path(cert));
        add("key-file", path(key));
        add("token-file", path(token));
        for name in ["allow-target"].into_iter().chain(LIMITS).filter(|name| self.contains(name)) {
            add(name, self.text(name).to_owned());
        }
        if self.is_on("udp") {
            add("udp", "1".into());
        }
        if self.is_on("tun") {
            add("tun-helper", path(package.bin("twinferry-tun")));
            add("mtu", self.number("mtu"));
        }
        args
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Sandbox;
    use std::fs;

    fn read(sandbox: &Sandbox, text: &str) -> Result<Option<Settings>> {
        fs::create_dir_all(&sandbox.package.config_dir).unwrap();
        fs::write(sandbox.package.config_file(), text).unwrap();
        Settings::read(&sandbox.package)
    }

    #[test]
    fn a_missing_file_is_not_an_empty_configuration() {
        let sandbox = Sandbox::new();
        assert_eq!(Settings::read(&sandbox.package).unwrap(), None);
        assert_eq!(Settings::load(&sandbox.package).unwrap_err().to_string(), "请先运行 twinferry setup");
    }

    #[test]
    fn the_schema_is_closed_and_typed() {
        let sandbox = Sandbox::new();
        let valid = Settings::defaults(&sandbox.package);
        assert_eq!(read(&sandbox, &valid.to_file_text()).unwrap().unwrap(), valid);
        for (key, value, expected) in [
            ("proxy", json!("x"), "未知配置项：proxy"),
            ("port", json!("57723"), "配置项类型不正确：port"),
            ("connect-timeout", json!(1), "配置项类型不正确：connect-timeout"),
            ("uu", json!(null), "配置项类型不正确：uu"),
            ("cloudflare", json!("yes"), "配置项类型不正确：cloudflare"),
        ] {
            let mut changed = valid.clone();
            changed.set(key, value);
            assert_eq!(read(&sandbox, &changed.to_file_text()).unwrap_err().to_string(), expected);
        }
        for key in ["name", "identity", "host", "port", "udp", "tun", "mtu", "uu"] {
            let mut changed = valid.clone();
            changed.remove(key);
            let fault = read(&sandbox, &changed.to_file_text()).unwrap_err();
            assert_eq!(fault.to_string(), format!("配置缺失：{key}"));
        }
        for text in ["", "{", "[]", "null", "\"name\""] {
            assert!(read(&sandbox, text).unwrap_err().to_string().starts_with("配置文件格式错误"), "{text}");
        }
    }

    #[test]
    fn files_written_by_an_older_version_survive_a_round_trip() {
        let text = r#"{
  "name": "exit.example.com",
  "identity": "/身份/identity",
  "host": "::",
  "port": 57723,
  "udp": false,
  "tun": true,
  "mtu": 1400,
  "uu": false,
  "stall-timeout": "0300000",
  "cloudflare-token": "/k/token",
  "cloudflare": true
}
"#;
        let sandbox = Sandbox::new();
        assert_eq!(read(&sandbox, text).unwrap().unwrap().to_file_text(), text);
        // 重复的键以最后一个为准。
        let repeated = text.replacen("\"host\"", "\"port\": 1,\n  \"host\"", 1);
        assert_eq!(read(&sandbox, &repeated).unwrap().unwrap().number("port"), "57723");
    }

    #[test]
    fn the_exit_receives_paths_and_only_the_limits_that_were_set() {
        let sandbox = Sandbox::new();
        let mut settings = Settings::defaults(&sandbox.package);
        settings.set("identity", "/id");
        let common = ["--host", "127.0.0.1", "--port", "57723", "--cert-file", "/id/server-chain.pem"];
        let files = ["--key-file", "/id/server-key.pem", "--token-file", "/id/client.token"];
        assert_eq!(settings.server_args(&sandbox.package), [&common[..], &files].concat());
        settings.set("dns-ttl", "007");
        settings.set("allow-target", "127.0.0.1:80");
        settings.set("tun", true);
        settings.set("udp", true);
        let helper = sandbox.package.bin("twinferry-tun").to_string_lossy().into_owned();
        let limits = ["--allow-target", "127.0.0.1:80", "--dns-ttl", "007"];
        let packets = ["--udp", "1", "--tun-helper", &helper, "--mtu", "1280"];
        assert_eq!(settings.server_args(&sandbox.package), [&common[..], &files, &limits, &packets].concat());
    }
}
