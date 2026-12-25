//! `setup`：保存配置，必要时签发出口身份。
//!
//! 先在配置目录下的临时目录里备好全部内容，通过与启动时相同的检查之后才改名就位。任何一步失败都不
//! 改动原有的配置和身份。

use crate::{
    check::{Profile, check, check_name, check_server},
    command::execute,
    files::{create_dir, failed, write_new},
    options::{Edits, parse},
    package::{Package, Role, normalize},
    settings::{Identity, Settings},
};
use aws_lc_rs::rand;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;
use std::{
    env, fs,
    path::{Path, PathBuf},
};
use tokio::process::Command;
use twinferry_base::{
    Fault, Result,
    cli::{parse_integer, parse_port},
    config::TOKEN_LENGTH,
};
use uuid::Uuid;

/// 保存后的配置，以及在客户端上配置这个出口所需的内容。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    config_file: PathBuf,
    #[serde(flatten)]
    profile: Profile,
    uu: bool,
    cloudflare: bool,
    /// 轮换之前的身份目录。它仍然保留，可以用 `--identity` 换回。
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_identity: Option<String>,
}

pub async fn setup(package: &Package, args: Vec<String>) -> Result<Outcome> {
    if !package.state.is_absolute() || !package.config_dir.is_absolute() {
        return Err(Fault::plain("XDG 目录必须是绝对路径"));
    }
    let edits = parse(args)?;
    let previous = Settings::read(package)?;
    let settings = merge(package, previous.as_ref(), &edits)?;

    create_dir(&package.config_dir)?;
    let identity = PathBuf::from(settings.text("identity"));
    // 旧配置的路径失效时不能悄悄换一套身份；首次签发也不得覆盖同名目录。
    let first = previous.is_none() && !edits.values.contains("identity") && !identity.exists();
    let fresh = edits.new_identity || first;
    let stage = Stage::create(&package.config_dir)?;
    let mut pending = settings.clone();
    if fresh {
        let directory = stage.0.join("identity");
        issue(package, settings.text("name"), &directory).await?;
        pending.set("identity", directory.to_string_lossy());
    }
    let mut profile = check_server(package, &pending).await?;
    for role in [Role::Uu, Role::Cloudflare].into_iter().filter(|role| settings.enabled(*role)) {
        check(package, &pending, role).await?;
    }
    let config = stage.0.join("config.json");
    write_new(&config, &settings.to_file_text())?;
    if fresh {
        rename(&stage.0.join("identity"), &identity)?;
    }
    rename(&config, &package.config_file())?;

    let Identity { token, ca, .. } = settings.identity();
    profile.token_file = token;
    profile.ca_file = profile.ca_file.map(|_| ca);
    Ok(Outcome {
        config_file: package.config_file(),
        profile,
        uu: settings.enabled(Role::Uu),
        cloudflare: settings.enabled(Role::Cloudflare),
        previous_identity: previous.filter(|_| edits.new_identity).map(|previous| previous.text("identity").to_owned()),
    })
}

/// 由默认值、已有配置和本次选项得到新配置。没有给出的项保持原值。
fn merge(package: &Package, previous: Option<&Settings>, edits: &Edits) -> Result<Settings> {
    let mut settings = Settings::defaults(package);
    settings.merge(previous.cloned().unwrap_or_default());
    settings.merge(edits.values.clone());
    let given = |key: &str| edits.values.contains(key).then(|| edits.values.text(key));
    for key in ["identity", "uu-config", "cloudflare-token"] {
        if let Some(path) = given(key) {
            // 保存的配置由后台进程使用，不能依赖执行 setup 时的目录。
            settings.set(key, normalize(&env::current_dir()?.join(path)).to_string_lossy());
        }
    }
    // 给出组件的文件就是要启用它，除非同时写明停用。
    for (file, switch) in [("uu-config", "uu"), ("cloudflare-token", "cloudflare")] {
        if given(file).is_some_and(|path| !path.is_empty()) && !edits.values.contains(switch) {
            settings.set(switch, true);
        }
    }
    if edits.unrestricted {
        if given("allow-target").is_some() {
            return Err(Fault::plain("不能同时限制和解除目标限制"));
        }
        settings.remove("allow-target");
    }
    if edits.new_identity {
        if given("identity").is_some() {
            return Err(Fault::plain("--identity 与 --new-identity 不能同时使用"));
        }
        let directory = package.config_dir.join(format!("identity-{}", Uuid::new_v4()));
        settings.set("identity", directory.to_string_lossy());
    }
    if let Some(port) = given("port") {
        settings.set("port", parse_port(port, "监听端口")?);
    }
    if let Some(mtu) = given("mtu") {
        settings.set("mtu", parse_integer(mtu, "MTU")?);
    }
    check_name(settings.text("name"))?;
    Ok(settings)
}

/// 在新目录中签发一套独立的 CA、证书和客户端凭据。
async fn issue(package: &Package, name: &str, directory: &Path) -> Result<()> {
    create_dir(directory)?;
    let mut command = Command::new(package.root.join("lib/twinferry-identity"));
    execute(command.arg(name).current_dir(directory).env_clear()).await?;
    let mut secret = [0; TOKEN_LENGTH];
    rand::fill(&mut secret).expect("系统随机数可用");
    write_new(&Identity::at(directory).token, &format!("{}\n", URL_SAFE_NO_PAD.encode(secret)))
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to).map_err(failed("rename", to))
}

/// 与目标同处一个文件系统的临时目录，离开时连同没有就位的内容一起删除。
struct Stage(PathBuf);

impl Stage {
    fn create(parent: &Path) -> Result<Self> {
        let path = parent.join(format!(".setup-{}", Uuid::new_v4()));
        create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Sandbox;

    fn merged(package: &Package, previous: Option<&Settings>, args: &[&str]) -> Result<Settings> {
        merge(package, previous, &parse(args.iter().map(|arg| (*arg).to_owned()).collect())?)
    }

    #[test]
    fn options_override_saved_settings_and_the_rest_is_kept() {
        let sandbox = Sandbox::new();
        let package = &sandbox.package;
        let first =
            merged(package, None, &["--stall-timeout", "050", "--port=008443", "--allow-target", "a.test:1"]).unwrap();
        assert_eq!((first.number("port"), first.text("stall-timeout")), ("8443".into(), "050"));
        assert_eq!(first.text("identity"), package.config_dir.join("identity").to_str().unwrap());
        let second = merged(package, Some(&first), &["--unrestricted", "--udp", "--host=::"]).unwrap();
        assert!(!second.contains("allow-target") && second.is_on("udp"));
        assert_eq!([second.text("host"), second.text("stall-timeout")], ["::", "050"]);
        // 键的次序不变，新增的项排在最后。
        let third = merged(package, Some(&first), &["--dns-ttl=1", "--name", "b.test"]).unwrap();
        assert_eq!(
            third.to_file_text(),
            first
                .to_file_text()
                .replace("exit.twinferry.test", "b.test")
                .replace("a.test:1\"", "a.test:1\",\n  \"dns-ttl\": \"1\"")
        );
    }

    #[test]
    fn naming_a_component_file_enables_it_unless_disabled() {
        let sandbox = Sandbox::new();
        let package = &sandbox.package;
        let here = env::current_dir().unwrap();
        let both = merged(package, None, &["--uu-config=x/../h.toml", "--cloudflare-token", "./k"]).unwrap();
        assert!(both.enabled(Role::Uu) && both.enabled(Role::Cloudflare));
        assert_eq!(both.text("uu-config"), here.join("h.toml").to_str().unwrap());
        assert_eq!(both.text("cloudflare-token"), here.join("k").to_str().unwrap());
        let off = merged(package, Some(&both), &["--no-uu", "--uu-config=/h", "--no-cloudflare"]).unwrap();
        assert!(!off.enabled(Role::Uu) && !off.enabled(Role::Cloudflare));
        assert_eq!([off.text("uu-config"), off.text("cloudflare-token")], ["/h", both.text("cloudflare-token")]);
        assert!(merged(package, Some(&off), &["--cloudflare"]).unwrap().enabled(Role::Cloudflare));
        assert!(!merged(package, None, &["--uu-config="]).unwrap().enabled(Role::Uu));
    }

    #[test]
    fn contradictions_and_bad_numbers_are_refused() {
        let sandbox = Sandbox::new();
        for (args, expected) in [
            (&["--unrestricted", "--allow-target="][..], "不能同时限制和解除目标限制"),
            (&["--new-identity", "--identity", "/x"], "--identity 与 --new-identity 不能同时使用"),
            (&["--port", "65536"], "监听端口不合法: 65536"),
            (&["--port=-1"], "监听端口不合法: -1"),
            (&["--mtu", "1e3"], "MTU不合法: 1e3"),
            (&["--name", "a..b"], "--name 需要有效的证书 DNS 名或 IP，国际化域名请使用 Punycode"),
        ] {
            assert_eq!(merged(&sandbox.package, None, args).unwrap_err().to_string(), expected);
        }
        let rotated = |previous| merged(&sandbox.package, previous, &["--new-identity"]).unwrap();
        let (one, two) = (rotated(None), rotated(None));
        assert!(one.text("identity").starts_with(sandbox.package.config_dir.join("identity-").to_str().unwrap()));
        assert_ne!(one.text("identity"), two.text("identity"));
    }
}
