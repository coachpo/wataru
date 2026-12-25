//! 一次性的软件包目录与用户目录。
//!
//! 软件包布局与正式成品相同。`bin/twinferry` 是 `program.rs`，因此出口是真实的；UU 与 cloudflared
//! 是 sh 脚本，只实现管理器用到的接口。命令都在带有敌意变量的环境中执行。

use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    env, fs,
    os::{
        fd::AsRawFd,
        unix::fs::{PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    process::{self, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpSocket, UnixStream},
    process::Command,
    time::{sleep, timeout},
};

pub const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../core/test/fixtures");
/// 用户 shell 中的凭据，不得出现在任何输出、日志或子进程里。
const MARKER: &str = "unexpected-inherited-credential";
const PATIENCE: Duration = Duration::from_secs(30);

/// 以 PID 文件代表账号的唯一实例，与真实组件一样由 `XDG_STATE_HOME` 定位。
const UU_HOST: &str = r#"
state="$XDG_STATE_HOME/uu-transport"
running() { [ -f "$state/pid" ] && kill -0 "$(cat "$state/pid")" 2>/dev/null; }
case "$1" in
version) echo "uu-host 0.0.0" ;;
check-config)
  if [ -n "$3" ] && ! grep -q valid "$3"; then echo "invalid configuration: $3" >&2; exit 1; fi
  echo '{"valid":true,"role":"host"}' ;;
status)
  if running; then echo '{"role":"host","session":"waiting_login"}'
  else echo '{"role":"host","session":"stopped"}'; fi ;;
login) echo "login $2 $3"; exit 7 ;;
run)
  if running; then echo "address in use" >&2; exit 1; fi
  trap 'rm -f "$state/pid"; exit 0' TERM
  mkdir -p "$state"; echo $$ > "$state/pid"
  while :; do sleep 0.05; done ;;
esac
"#;

/// 行为由令牌文件的内容决定：`invalid` 被拒绝，`offline` 启动后退出，数字是就绪接口的端口。
const CLOUDFLARED: &str = r#"
if [ "$1" = --version ]; then echo "cloudflared version 0.0.0 (test)"; exit; fi
for file; do :; done
token=$(cat "$file")
echo "arguments: $*" >&2
if [ "$token" = invalid ]; then echo "Provided Tunnel token is not valid." >&2; exit 1; fi
trap 'exit 0' TERM
echo "INF Starting tunnel tunnelID=00000000-0000-0000-0000-000000000001" >&2
if [ "$token" = offline ]; then echo "ERR edge discovery: no such host" >&2; exit 1; fi
echo "INF Starting metrics server on 127.0.0.1:$token/metrics" >&2
while :; do sleep 0.05; done
"#;

/// 一次命令的结果。
#[derive(Debug)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|_| panic!("需要 JSON 输出：{self:?}"))
    }

    /// 失败时标准错误上的说明，不含固定的前缀。
    pub fn reason(&self) -> &str {
        assert_eq!((self.code, &*self.stdout), (1, ""), "{self:?}");
        self.stderr.strip_prefix("twinferry: ").unwrap_or_else(|| panic!("需要错误说明：{self:?}")).trim_end()
    }
}

/// 一个隔离的用户，以及它解包的软件包。
pub struct User {
    pub directory: PathBuf,
    pub home: PathBuf,
    pub root: PathBuf,
    /// 留给出口的端口。
    pub port: String,
    /// 绑定而不监听：出口仍可使用这个端口，系统不会再把它分配给别的程序。
    _reserved: TcpSocket,
}

impl User {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("manager-{}-{}", process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        // 与构建产物同处一个文件系统，软件包可以直接使用硬链接。
        let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let reserved = TcpSocket::new_v4().unwrap();
        reserved.set_reuseaddr(true).unwrap();
        reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let user = Self {
            // 状态目录比套接字地址的长度上限更深。
            home: directory.join("用户".repeat(30)),
            root: directory.join("package A"),
            directory,
            port: reserved.local_addr().unwrap().port().to_string(),
            _reserved: reserved,
        };
        fs::create_dir_all(&user.home).unwrap();
        assemble(&user.root);
        user
    }

    /// 配置只含出口，并完成首次 `setup`。
    pub async fn configured(options: &[&str]) -> Self {
        let user = Self::new();
        user.setup(&[&["--name", "127.0.0.1", "--port", &user.port], options].concat()).await;
        user
    }

    pub fn state(&self) -> PathBuf {
        self.home.join("state/twinferry")
    }

    pub fn config_file(&self) -> PathBuf {
        self.home.join("config/twinferry/config.json")
    }

    pub fn pid_file(&self) -> PathBuf {
        self.state().join("manager.pid")
    }

    /// 直接连接监管者。状态目录较深，经描述符目录引用。
    pub fn connect(&self, manager: u32) -> UnixStream {
        let directory = fs::File::open(self.state()).unwrap();
        let path = format!("/proc/self/fd/{}/.simple-tunnel-{manager}.sock", directory.as_raw_fd());
        let stream = std::os::unix::net::UnixStream::connect(path).unwrap();
        stream.set_nonblocking(true).unwrap();
        UnixStream::from_std(stream).unwrap()
    }

    /// 排入一个操作，应答留在连接里。
    pub async fn submit(&self, manager: u32, action: &str) -> UnixStream {
        let request = json!({
            "root": self.root, "configFile": self.config_file(), "pidFile": self.pid_file(), "action": action,
        });
        let mut stream = self.connect(manager);
        stream.write_all(request.to_string().as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        // 不合法的请求立即得到答复。它的答复到达时，先到的那一条已经排入队列。
        let mut fence = self.connect(manager);
        fence.shutdown().await.unwrap();
        fence.read_to_end(&mut Vec::new()).await.unwrap();
        stream
    }

    /// 让 `uu-host run` 停在登记实例之前，直到返回的文件出现。
    pub fn hold_uu(&self) -> PathBuf {
        let gate = self.directory.join("gate");
        let hold = format!("[ \"$1\" != run ] || while [ ! -e '{}' ]; do sleep 0.02; done", gate.display());
        fs::remove_file(self.root.join("bin/uu-host")).unwrap();
        script(&self.root.join("bin/uu-host"), &format!("{hold}{UU_HOST}"));
        gate
    }

    /// 后台启动已经发布的监管者，此时初次启动还没有结束。
    pub async fn starting(&self) -> u32 {
        let manager = async || fs::read_to_string(self.pid_file()).ok()?.trim().parse().ok();
        let manager = eventually("监管者", manager).await;
        eventually("组件派生", async || self.log("uu").contains("启动 pid=").then_some(())).await;
        manager
    }

    pub fn log(&self, role: &str) -> String {
        fs::read_to_string(self.state().join(format!("{role}.log"))).unwrap_or_default()
    }

    pub fn command_from(&self, root: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(root.join("bin/twinferry"));
        command.args(args).current_dir(&self.home).stdin(Stdio::null()).kill_on_drop(true).env_clear().envs([
            ("HOME", self.home.as_os_str()),
            ("XDG_STATE_HOME", self.home.join("state").as_os_str()),
            ("XDG_CONFIG_HOME", self.home.join("config").as_os_str()),
        ]);
        for name in ["TUNNEL_TOKEN", "HTTPS_PROXY", "LD_LIBRARY_PATH", "NODE_OPTIONS", "UU_SIGN_KEY"] {
            command.env(name, MARKER);
        }
        // 出口的环境回退值，不能影响管理器的结论。
        command.envs([("TUNNEL_TOKEN_FILE", "/not/a/token"), ("TUNNEL_ALLOW_TARGET", "localhost:1")]);
        command.env("PATH", "/nonexistent");
        command
    }

    pub fn command(&self, args: &[&str]) -> Command {
        self.command_from(&self.root, args)
    }

    /// 同 [`Self::command`]，但先由 sh 执行 `prelude`，模拟调用者的 shell 设置。
    pub fn command_after(&self, prelude: &str, args: &[&str]) -> Command {
        let own = self.command(args);
        let mut command = Command::new("/bin/sh");
        command.args(["-c", &format!("{prelude}\nexec \"$0\" \"$@\"")]).arg(own.as_std().get_program()).args(args);
        command.current_dir(&self.home).stdin(Stdio::null()).kill_on_drop(true).env_clear();
        command.envs(own.as_std().get_envs().filter_map(|(name, value)| Some((name, value?))));
        command
    }

    pub async fn run(&self, args: &[&str]) -> Output {
        self.finish(self.command(args)).await
    }

    pub async fn finish(&self, mut command: Command) -> Output {
        let output = timeout(PATIENCE * 2, command.output()).await.expect("命令没有结束").unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        let output = Output {
            code: output.status.code().expect("命令不应被信号结束"),
            stdout: text(output.stdout),
            stderr: text(output.stderr),
        };
        self.assert_no_secret(&output.stdout);
        self.assert_no_secret(&output.stderr);
        output
    }

    fn assert_no_secret(&self, text: &str) {
        assert!(!text.contains(MARKER) && !text.contains("PRIVATE KEY"), "{text}");
        if let Ok(token) = fs::read_to_string(self.home.join("config/twinferry/identity/client.token")) {
            assert!(!text.contains(token.trim()), "{text}");
        }
    }

    /// 成功的 `setup`。
    pub async fn setup(&self, options: &[&str]) -> Value {
        let output = self.run(&[&["setup"], options].concat()).await;
        assert_eq!((output.code, &*output.stderr), (0, ""));
        output.json()
    }

    /// 执行操作并核对退出码。
    pub async fn manage(&self, args: &[&str], code: i32) -> Value {
        let output = self.run(args).await;
        assert_eq!(output.code, code, "{args:?} {output:?}");
        output.json()
    }

    pub async fn stop(&self) {
        assert_eq!(self.manage(&["stop"], 0).await["manager"], Value::Null);
        assert!(!self.pid_file().exists());
        self.assert_no_secret(&["server", "uu", "cloudflare", "manager"].map(|role| self.log(role)).concat());
    }

    /// 反复查询一个组件，直到它满足条件。
    pub async fn until(&self, role: &str, reached: impl Fn(&Value) -> bool) -> Value {
        eventually(role, async || {
            let report = self.run(&[role, "status"]).await.json();
            Some(report["components"][role].clone()).filter(&reached)
        })
        .await
    }
}

impl Drop for User {
    /// 失败的用例可能还有监管者在运行。它被强制结束后，组件自行退出。
    fn drop(&mut self) {
        if let Some(pid) = fs::read_to_string(self.pid_file()).ok().and_then(|pid| pid.trim().parse().ok())
            // 记录可能已经失效，进程号可能属于别的程序。
            && fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|program| program.starts_with(&self.directory))
        {
            kill(pid, Signal::KILL);
        }
        let _ = fs::remove_dir_all(&self.directory);
    }
}

/// 组装软件包目录。
pub fn assemble(root: &Path) {
    let program = env!("CARGO_BIN_EXE_twinferry-fixture");
    for directory in ["bin", "lib", "examples"] {
        fs::create_dir_all(root.join(directory)).unwrap();
    }
    fs::hard_link(program, root.join("bin/twinferry")).unwrap();
    symlink("twinferry", root.join("bin/twinferry-server")).unwrap();
    fs::hard_link(program, root.join("lib/twinferry-identity")).unwrap();
    script(&root.join("bin/uu-host"), UU_HOST);
    script(&root.join("bin/cloudflared"), CLOUDFLARED);
    fs::write(root.join("examples/cloudflared.yml"), "{}\n").unwrap();
    fs::write(root.join("VERSION"), "1.2.3\n").unwrap();
}

/// 写出一个可执行脚本。
///
/// 由子进程写入：并行的用例正在创建进程时，本进程持有的可写描述符会让紧接着的执行报 `ETXTBSY`。
pub fn script(file: &Path, body: &str) {
    let write = ["-c", "printf %s \"$1\" > \"$0\" && chmod 755 \"$0\""];
    let written =
        std::process::Command::new("/bin/sh").args(write).arg(file).arg(format!("#!/bin/sh\n{body}")).status();
    assert!(written.unwrap().success());
}

/// 过久没有结果就是失败，不让整个测试一直挂着。
pub async fn soon<T>(what: &str, work: impl Future<Output = T>) -> T {
    timeout(PATIENCE, work).await.unwrap_or_else(|_| panic!("没有等到：{what}"))
}

pub async fn eventually<T>(what: &str, mut attempt: impl AsyncFnMut() -> Option<T>) -> T {
    let search = async {
        loop {
            if let Some(found) = attempt().await {
                return found;
            }
            sleep(Duration::from_millis(20)).await;
        }
    };
    soon(what, search).await
}

pub fn pid(value: &Value) -> u32 {
    value.as_u64().unwrap_or_else(|| panic!("需要 PID：{value}")).try_into().unwrap()
}

pub fn kill(pid: u32, signal: Signal) {
    let _ = kill_process(Pid::from_raw(pid.cast_signed()).unwrap(), signal);
}

pub async fn gone(pid: u32) {
    eventually("进程退出", async || (!Path::new(&format!("/proc/{pid}")).exists()).then_some(())).await;
}

/// 进程的环境变量名。
pub fn environment(pid: u32) -> BTreeSet<String> {
    let text = String::from_utf8(fs::read(format!("/proc/{pid}/environ")).unwrap()).unwrap();
    assert!(!text.contains(MARKER), "{text}");
    text.split_terminator('\0').map(|entry| entry.split_once('=').unwrap().0.to_owned()).collect()
}

pub fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}
