//! `daemon` 角色的命令行：前台监管、后台启动、状态查询和停止。

use crate::{
    Kernel, Role,
    instance::{Answer, Identity, Instance, resolve},
    launch::{Failure, reclaim},
    messages::LaunchReply,
    supervisor::{Config, Parent, supervise},
};
use rustix::process::setsid;
use std::{
    fs::OpenOptions,
    io::{self, Write},
    path::PathBuf,
    time::Duration,
};
use tokio::{
    process::Command,
    select,
    signal::unix::{SignalKind, signal},
};
use wataru_base::{Fault, Result, clock::Timer, config::file_fault};
use wataru_process::{instance::read_pid, ipc};
use wataru_roles::cli::parse_timeout;

/// 等待后台实例完成首次监听的期限。
pub const STARTUP_LIMIT: Duration = Duration::from_secs(15);

const HELP: &str = "\
用法: wataru-core daemon [守护参数] [-- 隧道程序参数]

  --entry <角色>           要守护的角色：server（默认）或 client，也接受以 server.js、client.js 结尾的路径
  --restart-delay <毫秒>   重启延迟基值（默认 1000，快速失败时加倍）
  --max-delay <毫秒>       反复快速失败时的退避上限（默认 30000）
  --detach                 转入后台运行，等待首次监听
  --status                 查询该 pid 文件与入口对应的监管状态
  --stop                   请求对应的守护进程停止并等待子进程退出
  --log <路径>             后台模式的日志文件（默认 /tmp/wataru.log）
  --pid-file <路径>        pid 文件（默认 /tmp/wataru-daemon.pid）
  --help                   显示本帮助

示例:
  wataru-core daemon                                     # 前台守护服务器，环境提供凭据和证书
  wataru-core daemon -- --port 57723 --token-file /path/to/token --cert-file /path/to/cert --key-file /path/to/key
  wataru-core daemon --entry client -- --server proxy.example.com:57723 --token-file /path/to/token
  wataru-core daemon --detach                            # 后台守护
  wataru-core daemon --stop                              # 停止同一入口及 pid 文件对应的守护进程
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Detach,
    Status,
    Stop,
}

struct Options {
    config: Config,
    action: Option<Action>,
    log_file: String,
    help: bool,
}

impl Options {
    fn parse(kernel: &Kernel, args: &[String]) -> Result<Self> {
        let mut entry = (Role::Server, kernel.entry(Role::Server));
        let mut pid_file = PathBuf::from("/tmp/wataru-daemon.pid");
        let mut log_file = "/tmp/wataru.log".to_owned();
        let (mut restart_delay, mut max_delay) = (1_000, 30_000);
        let (mut action, mut help) = (None, false);
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            if arg == "--" {
                break;
            }
            let (flag, inline) = match arg.split_once('=') {
                Some((flag, value)) => (flag, Some(value)),
                None => (arg.as_str(), None),
            };
            let mut value = || match inline {
                Some(value) => Ok(value),
                None => rest.next().map(String::as_str).ok_or_else(|| Fault::plain(format!("参数 {flag} 缺少取值"))),
            };
            match flag {
                "--entry" => entry = parse_entry(kernel, value()?)?,
                "--restart-delay" => restart_delay = parse_timeout(value()?, "首次重启延迟")?,
                "--max-delay" => max_delay = parse_timeout(value()?, "退避上限")?,
                "--log" => value()?.clone_into(&mut log_file),
                "--pid-file" => pid_file = resolve(value()?)?,
                "--detach" | "--status" | "--stop" if inline.is_some() || action.is_some() => {
                    return Err(Fault::plain("监管操作只接受一个无参数的 --detach、--status 或 --stop"));
                }
                "--detach" => action = Some(Action::Detach),
                "--status" => action = Some(Action::Status),
                "--stop" => action = Some(Action::Stop),
                "-h" | "--help" => help = true,
                _ => return Err(Fault::plain(format!("未知参数 {flag}"))),
            }
        }
        if max_delay < restart_delay {
            return Err(Fault::plain("退避上限不能小于首次重启延迟"));
        }
        let (role, entry) = entry;
        let config = Config {
            identity: Identity { role, entry, pid_file },
            args: rest.cloned().collect(),
            restart_delay: Duration::from_millis(restart_delay),
            max_delay: Duration::from_millis(max_delay),
        };
        Ok(Self { config, action, log_file, help })
    }
}

/// 角色名，或指向 `server.js`、`client.js` 的路径。路径原样作为入口标识，与以同一路径启动的旧版实例互认。
fn parse_entry(kernel: &Kernel, value: &str) -> Result<(Role, String)> {
    let roles = [Role::Server, Role::Client];
    if let Some(role) = roles.into_iter().find(|role| value == role.name()) {
        return Ok((role, kernel.entry(role)));
    }
    let path = resolve(value)?;
    match roles.into_iter().find(|role| path.ends_with(role.file())) {
        Some(role) => Ok((role, path.to_string_lossy().into_owned())),
        None => Err(Fault::plain(format!("不支持的入口 {value}，请使用 server 或 client"))),
    }
}

/// 命令的输出。读端提前关闭不影响命令结果。
fn print(text: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}

pub async fn run(kernel: Kernel, args: Vec<String>) -> Result<i32> {
    let Options { config, action, log_file, help } = Options::parse(&kernel, &args)?;
    if help {
        print(HELP);
        return Ok(0);
    }
    let identity = &config.identity;
    match action {
        Some(Action::Status) => manage(identity, "--status", 3).await,
        Some(Action::Stop) => manage(identity, "--stop", 0).await,
        Some(Action::Detach) => match Parent::inherited()? {
            None => {
                identity.take_over().await?;
                detach(&kernel, identity.role, &args, &log_file).await
            }
            // 由启动器派生。启动器可能在查询旧实例期间离开，不能因此把自己当成启动器再派生一次。
            Some(mut parent) => {
                setsid().map_err(io::Error::from)?;
                let Some(instance) = parent.acquire(identity).await? else { return Ok(0) };
                Ok(supervise(kernel, config, instance, None, Some(parent)).await)
            }
        },
        None => {
            let instance = Instance::acquire(identity).await?;
            Ok(supervise(kernel, config, instance, None, None).await)
        }
    }
}

/// 查询或停止已有实例。退出码供脚本判断，`missing` 是没有实例时的取值。
async fn manage(identity: &Identity, action: &str, missing: i32) -> Result<i32> {
    let mut answer = Answer { code: missing, text: "未运行".into() };
    if let Some(pid) = read_pid(&identity.pid_file)? {
        match identity.ask(pid, action).await? {
            Some(found) => answer = found,
            // 查询不改动状态目录，失效记录留给停止和下次启动清理。
            None if action == "--stop" => identity.clear(pid).await?,
            None => {}
        }
    }
    print(&format!("{} {}\n", identity.role.name(), answer.text));
    Ok(answer.code)
}

/// 用相同参数在后台再启动一份自己，等它完成首次监听。
async fn detach(kernel: &Kernel, role: Role, args: &[String], log_file: &str) -> Result<i32> {
    let log = OpenOptions::new().append(true).create(true).open(log_file).map_err(|e| file_fault(&e, log_file))?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let ((sender, mut receiver), channel) = ipc::pair()?;
    let mut child = Command::new(&kernel.program)
        .arg("daemon")
        .args(args)
        .env(ipc::ENV, "stdin")
        .stdin(channel)
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .map_err(|error| Fault::plain(format!("spawn {} {}", kernel.program.display(), Fault::from(error))))?;
    let mut limit = Timer::after(STARTUP_LIMIT);
    let reply = select! {
        biased;
        _ = interrupt.recv() => None,
        _ = terminate.recv() => None,
        reply = receiver.recv() => reply,
        () = limit.expired() => {
            let _ = writeln!(io::stderr(), "等待后台启动超过 {}ms", STARTUP_LIMIT.as_millis());
            None
        }
    };
    let cause = match reply {
        Some(LaunchReply::Status(status)) if matches!(child.try_wait(), Ok(None)) => {
            print(&format!("{} 已转入后台: {status}\n日志: {log_file}\n", role.name()));
            return Ok(0);
        }
        Some(LaunchReply::Error(error)) => Failure::Reported(error),
        _ => Failure::Withdraw(Fault::plain("后台启动失败")),
    };
    Err(reclaim(child, sender, receiver, cause).await.with_message(format!("后台启动失败，详见 {log_file}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Directory;
    use rustix::process::{Pid, test_kill_process};
    use serde_json::Value;
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    fn parse(args: &[&str]) -> Result<Options> {
        let kernel = Kernel { program: "/core/program".into(), directory: "/core".into(), identity: || Value::Null };
        Options::parse(&kernel, &args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
    }

    #[tokio::test]
    async fn detach_reaps_a_stalled_supervisor_even_after_eof() {
        for close in ["", "exec 0<&-"] {
            let directory = Directory::new("frozen");
            let path = directory.path();
            let program = path.join("daemon");
            let record = path.join("child");
            let script = format!("#!/bin/sh\ntrap '' TERM\n{close}\necho $$ > \"$2\"\nexec sleep 8\n");
            fs::write(&program, script).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            let kernel = Kernel { program, directory: path.to_owned(), identity: || Value::Null };
            let args = [record.to_string_lossy().into_owned()];
            let log = path.join("log");
            let mut start = std::pin::pin!(detach(&kernel, Role::Client, &args, log.to_str().unwrap()));
            let started = async {
                loop {
                    if let Ok(Some(pid)) = read_pid(&record) {
                        break Pid::from_raw(pid.cast_signed()).unwrap();
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            let pid = select! {
                result = &mut start => panic!("没有等监管者退出：{result:?}"),
                pid = started => pid,
            };
            // advance 推进时钟后会让出执行权，此时替身可能已经被强制回收。
            // 只在推进前检查仍在等待，不能把到期后的正常回收当成提前退出。
            tokio::time::pause();
            for secs in [15, 24] {
                select! {
                    biased;
                    result = &mut start => panic!("提前报告退出：{result:?}"),
                    () = std::future::ready(()) => {}
                }
                assert!(test_kill_process(pid).is_ok(), "期限前监管者必须仍在运行");
                tokio::time::advance(Duration::from_secs(secs)).await;
            }
            tokio::time::resume();
            let result = wataru_base::clock::within(Duration::from_secs(3), start).await.expect("没有强制结束");
            assert!(result.is_err());
            assert!(test_kill_process(pid).is_err(), "命令返回前必须回收监管者");
        }
    }

    #[test]
    fn defaults_and_both_spellings() {
        let Options { config, action, log_file, help } = parse(&[]).unwrap();
        let Identity { role, entry, pid_file } = config.identity;
        assert_eq!((role, entry.as_str()), (Role::Server, "/core/server.js"));
        assert_eq!(pid_file, Path::new("/tmp/wataru-daemon.pid"));
        assert_eq!((config.restart_delay, config.max_delay), (Duration::from_secs(1), Duration::from_secs(30)));
        assert_eq!((action, log_file.as_str(), help), (None, "/tmp/wataru.log", false));

        let args =
            ["--entry=client", "--max-delay", "2000", "--log=a=b", "--pid-file=/a/../b", "--stop", "--", "--stop"];
        let Options { config, action, log_file, .. } = parse(&args).unwrap();
        assert_eq!((config.identity.role, config.identity.entry.as_str()), (Role::Client, "/core/client.js"));
        assert_eq!(config.identity.pid_file, Path::new("/b"));
        assert_eq!((config.max_delay, log_file.as_str()), (Duration::from_secs(2), "a=b"));
        assert_eq!((action, config.args), (Some(Action::Stop), vec!["--stop".to_owned()]));
    }

    #[test]
    fn paths_to_either_role_keep_identifying_older_instances() {
        for (value, role, entry) in [
            ("/old/core/client.js", Role::Client, "/old/core/client.js"),
            ("/old/./core//server.js", Role::Server, "/old/core/server.js"),
            ("server", Role::Server, "/core/server.js"),
        ] {
            let identity = parse(&["--entry", value]).unwrap().config.identity;
            assert_eq!((identity.role, identity.entry.as_str()), (role, entry), "{value}");
        }
    }

    #[test]
    fn mistakes_are_named() {
        for (args, message) in [
            (&["--token=secret"][..], "未知参数 --token"),
            (&["extra"], "未知参数 extra"),
            (&["--entry"], "参数 --entry 缺少取值"),
            (&["--entry", "custom.js"], "不支持的入口 custom.js，请使用 server 或 client"),
            (&["--entry", "/a/myserver.js"], "不支持的入口 /a/myserver.js，请使用 server 或 client"),
            (&["--restart-delay", "0"], "首次重启延迟不合法: 0"),
            (&["--max-delay=2147483648"], "退避上限超过定时器范围: 2147483648"),
            (&["--max-delay", "999"], "退避上限不能小于首次重启延迟"),
            (&["--status", "--stop"], "监管操作只接受一个无参数的 --detach、--status 或 --stop"),
            (&["--detach=yes"], "监管操作只接受一个无参数的 --detach、--status 或 --stop"),
        ] {
            assert_eq!(parse(args).err().unwrap().to_string(), message);
        }
    }
}
