//! `twinferry` 的命令行。
//!
//! 成功的结果是标准输出上的一个 JSON 对象；失败是标准错误上的一行说明，退出码为 1，用法错误也不例外。

use crate::{
    command::{execute, exited, spawn_failed},
    control::{Action, manage, request},
    doctor::{doctor, ip_status},
    files::failed,
    install::{install, uninstall},
    package::{Package, Role},
    settings::Settings,
    setup::setup,
    supervisor::serve,
    uu,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, Write},
};
use tokio::process::Command;
use twinferry_base::{Fault, Result};

const HELP: &str = "\
用法：twinferry <命令>，或 twinferry <server|uu|cloudflare> <命令>
  install | uninstall          将本目录下的管理命令和出口程序链接到 ~/.local/bin，或撤销链接
  setup [--name DNS或IP] [--identity 既有目录 | --new-identity] [--host IP] [--port 端口]
        [--uu | --uu-config 文件] [--cloudflare-token 文件] [--udp] [--tun] [--mtu 1280..9000]
        [--no-uu] [--no-cloudflare] [--no-udp] [--no-tun] [--allow-target 主机:端口 | --unrestricted]
        [--max-connections N] [--dns-ttl 秒] [--connect-timeout 毫秒]
        [--heartbeat-timeout 毫秒] [--stall-timeout 毫秒]
  run                          前台监管（例如 systemd）
  start | stop | restart        后台管理全部已启用组件或指定组件
  status | logs                 查看本地状态或最近 80 行日志
  uu login                     在交互终端扫码登录
  ip status                    查看 TUN、转发和接口状态（不修改网络）
  doctor                       检查配置和运行组件；已监听时验证出口 TLS、认证与能力
  version                      查看软件包与组件版本";

/// 执行一条命令，返回退出码。
pub async fn run(package: Package, args: Vec<String>) -> Result<i32> {
    let mut words: Vec<&str> = args.iter().map(String::as_str).collect();
    let role = words.first().and_then(|name| Role::parse(name));
    if role.is_some() {
        words.remove(0);
    }
    let (action, rest) = words.split_first().map_or(("status", &[][..]), |(action, rest)| (*action, rest));
    match (role, action, rest) {
        (None, "setup", options) => {
            if request(&package, Action::Status, None).await?.is_some() {
                return Err(Fault::plain("配置前请先用 twinferry stop 停止服务"));
            }
            print(&setup(&package, options.iter().map(|option| (*option).to_owned()).collect()).await?);
        }
        (None, "ip", ["status"]) => print(&ip_status(&package, &Settings::load(&package)?).await),
        (_, _, [_, ..]) => return Err(Fault::plain(HELP)),
        (None, "install" | "uninstall", _) => {
            if request(&package, Action::Status, None).await?.is_some() {
                return Err(Fault::plain("切换安装目录前请先停止服务"));
            }
            print(&if action == "install" { install(&package)? } else { uninstall(&package)? });
        }
        (None, "help" | "--help" | "-h", _) => write(HELP),
        (None, "version", _) => print(&version(&package).await?),
        (None, "doctor", _) => {
            let (report, healthy) = doctor(&package).await?;
            print(&report);
            return Ok(i32::from(!healthy));
        }
        (None, "run", _) => return supervise(package).await,
        (Some(Role::Uu), "login", _) => return uu::login(&package, &Settings::load(&package)?).await,
        (role, "logs", _) => logs(&package, role).await?,
        (role, action, _) => {
            let action = Action::parse(action).ok_or_else(|| Fault::plain(HELP))?;
            let mut report = manage(&package, action, role).await?;
            // 管理器之外的实例占着账号时，这里的组件无法启动。
            if action == Action::Status && role == Some(Role::Uu) && report["components"]["uu"]["pid"].is_null() {
                let settings = Settings::read(&package)?.unwrap_or_default();
                report["unmanagedUU"] = uu::status(&package, &settings).await?;
            }
            print(&report);
            return Ok(exit_code(action, &report));
        }
    }
    Ok(0)
}

/// 读端提前关闭不改变命令的结果。
fn write(text: &str) {
    let _ = writeln!(io::stdout(), "{text}");
}

fn print(value: &impl Serialize) {
    write(&format!("{:#}", json!(value)));
}

/// 0 所选组件都可用，1 有错误或部分不可用，3 全部停止或没有启用的组件。停止成功总是 0。
fn exit_code(action: Action, report: &Value) -> i32 {
    if report["errors"].as_array().is_some_and(|errors| !errors.is_empty()) {
        return 1;
    }
    if action == Action::Stop {
        return 0;
    }
    let components = report["components"].as_object().into_iter().flat_map(|components| components.values());
    let states: Vec<_> = components
        .filter(|component| component["enabled"] == true)
        .map(|component| component["state"].as_str())
        .collect();
    if states.iter().all(|state| *state == Some("stopped")) {
        3
    } else {
        i32::from(!states.iter().all(|state| matches!(state, Some("listening" | "running"))))
    }
}

async fn version(package: &Package) -> Result<Value> {
    let file = package.root.join("VERSION");
    let own = fs::read_to_string(&file).map_err(failed("open", &file))?;
    let part = async |program: &str, argument: &str| {
        let output = execute(Command::new(package.bin(program)).arg(argument).env_clear()).await?;
        Ok::<_, Fault>(String::from_utf8_lossy(&output).trim().to_owned())
    };
    let arch = match env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    Ok(json!({
        "twinferry": own.trim(), "arch": arch,
        "uu": part("uu-host", "version").await?, "cloudflared": part("cloudflared", "--version").await?,
    }))
}

/// 监管者与命令是同一个进程：systemd 看管的主进程必须就是监管者。
async fn supervise(package: Package) -> Result<i32> {
    let mut code = 0;
    let report = async |report| {
        let report = json!(report);
        print(&report);
        // 没有组件启动成功，监管者随即退出。
        code = i32::from(report["manager"].is_null() && exit_code(Action::Start, &report) == 1);
        true
    };
    serve(package, None, report).await?;
    Ok(code)
}

async fn logs(package: &Package, role: Option<Role>) -> Result<()> {
    let files: Vec<_> = Role::selected(role).map(|role| package.log(role)).filter(|file| file.exists()).collect();
    if files.is_empty() {
        return Ok(());
    }
    let mut command = Command::new("tail");
    command.args(["-n", "80", "--"]).args(files);
    let status = command.status().await.map_err(spawn_failed(&command))?;
    if status.success() { Ok(()) } else { Err(exited(&command)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(action: Action, components: &[(bool, &str)], errors: &[&str]) -> i32 {
        let components = components.iter().enumerate();
        let components: serde_json::Map<_, _> = components
            .map(|(index, (enabled, state))| (index.to_string(), json!({ "enabled": enabled, "state": state })))
            .collect();
        exit_code(action, &json!({ "manager": null, "components": components, "errors": errors }))
    }

    #[test]
    fn exit_codes_distinguish_stopped_from_broken() {
        let status = |components: &[(bool, &str)]| code(Action::Status, components, &[]);
        assert_eq!(status(&[(true, "listening"), (true, "running"), (false, "disabled")]), 0);
        assert_eq!(status(&[(true, "stopped"), (true, "stopped"), (false, "disabled")]), 3);
        assert_eq!(status(&[(false, "disabled")]), 3);
        assert_eq!(status(&[]), 3);
        for state in ["starting", "backoff", "failed", "stopped"] {
            assert_eq!(status(&[(true, "listening"), (true, state)]), 1, "{state}");
        }
        assert_eq!(status(&[(true, "failed")]), 1);
        assert_eq!(code(Action::Start, &[(true, "listening")], &["uu 启动失败"]), 1);
        assert_eq!(code(Action::Stop, &[(true, "stopped")], &[]), 0);
        assert_eq!(code(Action::Restart, &[(true, "stopped")], &[]), 3);
    }
}
