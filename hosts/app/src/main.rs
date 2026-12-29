//! 内核唯一的可执行文件，按程序名或第一个参数分派角色。

use serde_json::json;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::exit,
};
use wataru_base::{Abort, Fault, Result, listener::local_host};
use wataru_fetch::Https;
use wataru_policy::{database::install_database, source};
use wataru_process::log::fail;
use wataru_roles::{client, server};
use wataru_supervisor::Kernel;
use wataru_tls::BridgeIdentity;
use wataru_transports::Program;

const USAGE: &str = "\
用法: wataru-core <角色> [选项]

  client      本地入口：HTTP、SOCKS5 与固定 TCP
  server      出口
  daemon      在后台监管 client 或 server
  loopback    把监听地址换成本机可连接的地址
  rules       从发行数据构建离线规则库
  version     显示版本

各角色的选项见 `wataru-core <角色> --help`。desktop、supervise、cloudflared-guard、local-tun、
subscription 与 recommended 由应用内部使用。
";

fn main() {
    wataru_process::enter();
    let mut args = env::args_os();
    let program = args.next().unwrap_or_default();
    // 快捷脚本也会把环境值转成参数。不能让 args() 的转换错误把原值写进 panic 日志。
    let mut args = args.map(|value| value.into_string().unwrap_or_else(|_| fail("命令行参数必须是 UTF-8 文本")));
    // GNU Linux 软件包只有一个可执行文件，管理命令与出口由程序名区分。
    #[cfg(target_os = "linux")]
    match Path::new(&program).file_name().and_then(|name| name.to_str()) {
        Some("wataru") => {
            require_native();
            wataru_manager::main(args.collect())
        }
        Some("wataru-server") => {
            require_native();
            server::main("wataru-server", args)
        }
        _ => {}
    }
    #[cfg(not(target_os = "linux"))]
    let _ = program;
    let role = args.next().unwrap_or_default();
    match role.as_str() {
        "client" => client::main(args),
        "server" => server::main("wataru-core server", args),
        "daemon" => wataru_supervisor::main(kernel(), args.collect()),
        "supervise" => wataru_supervisor::hosted(kernel()),
        "desktop" => wataru_control::main(kernel(), guard(), args.collect()),
        "cloudflared-guard" => wataru_transports::cloudflare::guard(args),
        #[cfg(target_os = "linux")]
        "manager" => wataru_manager::worker(args.collect()),
        "local-tun" => wataru_local_tun::main(args.collect()),
        "subscription" => subscription(&args.collect::<Vec<_>>()),
        "recommended" => wataru_rule_sources::recommended::main(),
        "loopback" => match args.next().as_deref().unwrap_or_default() {
            "--help" | "-h" => {
                println!("用法: wataru-core loopback <监听地址>\n\n将通配监听地址换成同族回环地址，其他地址原样输出。")
            }
            address => println!("{}", local_host(address)),
        },
        "rules" => build_rules(args.collect()).unwrap_or_else(|fault| fail(fault)),
        "version" => match args.next().as_deref() {
            Some("--help" | "-h") => println!("用法: wataru-core version\n\n显示内核版本。"),
            _ => println!("{}", env!("CARGO_PKG_VERSION")),
        },
        "help" | "--help" | "-h" => print!("{USAGE}"),
        _ => {
            eprint!("{USAGE}");
            exit(2);
        }
    }
}

/// 软件包装错架构时，系统可能悄悄经转译层运行它。内核记录的机型不受转译影响，Linux 6.1 起可读。
#[cfg(target_os = "linux")]
fn require_native() {
    if !is_native(fs::read_to_string("/proc/sys/kernel/arch").ok().as_deref()) {
        fail(format_args!("此 Wataru 软件包仅支持原生 {}，请使用对应架构的软件包。", env::consts::ARCH));
    }
}

/// `actual` 是内核记录的机型。较早的内核没有这项记录，不作判断。
#[cfg(any(target_os = "linux", test))]
fn is_native(actual: Option<&str>) -> bool {
    actual.is_none_or(|arch| arch.trim() == env::consts::ARCH)
}

/// 解析符号链接后的自身位置。入口标识由它组成，经不同的链接启动仍要认出同一个实例。
fn own_path() -> PathBuf {
    let path = env::current_exe().unwrap_or_else(|error| fail(format_args!("无法确定内核位置：{error}")));
    fs::canonicalize(&path).unwrap_or(path)
}

/// 应用包内的内核目录与可执行文件分开存放。目录只用来组成入口标识，见 [`Kernel::directory`]。
fn kernel() -> Kernel {
    let program = own_path();
    let parent = program.parent().unwrap_or(Path::new("/"));
    let contents = parent.parent().filter(|_| parent.ends_with("Contents/Helpers"));
    let directory = contents.map_or_else(|| parent.to_owned(), |contents| contents.join("Resources/core"));
    Kernel { program, directory, identity: || json!(BridgeIdentity::create()) }
}

fn guard() -> Program {
    Program { path: own_path(), args: vec!["cloudflared-guard".into()] }
}

/// 规则订阅的一次操作。每次都是独立的短命进程，不可信内容不进入长期运行的角色。
fn subscription(args: &[String]) -> ! {
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["download"] => wataru_rule_sources::subscription::main(),
        ["parse"] => wataru_rule_import::main(),
        ["validate"] => wataru_local_tun::validate_subscription(),
        _ => exit(2),
    }
}

/// 生成随包规则库。给出目录时使用其中的发行数据，否则在线获取最新一版。
fn build_rules(args: Vec<String>) -> Result<()> {
    const USAGE: &str = "用法: wataru-core rules 输出文件 [本地发行数据目录]";
    if args.iter().any(|arg| matches!(arg.as_str(), "--help" | "-h")) {
        println!("{USAGE}\n\n从发行数据生成离线规则库。省略目录时在线下载最新发行版。");
        return Ok(());
    }
    let (output, directory) = match &args[..] {
        [output] if !output.is_empty() => (output, None),
        [output, directory] if !output.is_empty() => (output, Some(directory)),
        _ => return Err(Fault::plain(USAGE)),
    };
    let release = match directory {
        Some(directory) => source::local_release(Path::new(directory))?,
        None => {
            let runtime = tokio::runtime::Runtime::new()?;
            let release = runtime.block_on(source::fetch_release(&Https::default(), None, &Abort::new()))?;
            release.ok_or_else(|| Fault::plain("没有可用的规则发行版"))?
        }
    };
    let database = install_database(Path::new(output), &release.to_json())?;
    println!("{} {output}", database.version());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_translated_program_is_recognised() {
        assert!(is_native(Some(&format!("{}\n", env::consts::ARCH))));
        assert!(is_native(None));
        for other in ["s390x\n", ""] {
            assert!(!is_native(Some(other)), "{other:?}");
        }
    }
}
