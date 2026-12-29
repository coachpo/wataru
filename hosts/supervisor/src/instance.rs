//! 实例归属：入口标识加 PID 文件。查询、停止、清理失效记录和占有实例都凭这两项核对。

use crate::{
    Kernel, Role,
    channel::{LIMIT, STOP_LIMIT},
};
use serde_json::json;
use std::{
    env, io,
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    signal::unix::{Signal, SignalKind, signal},
};
use wataru_base::{Fault, Result, clock::within};
use wataru_process::instance;

/// 消去 `.`、`..` 和重复的分隔符，得到绝对路径。不解析符号链接，也不要求路径存在。
///
/// 结果参与归属的逐字比较，新旧版本必须得到相同的文本。
pub fn resolve(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let path = path.as_ref();
    let absolute = if path.is_absolute() { path.to_owned() } else { env::current_dir()?.join(path) };
    let mut resolved = PathBuf::from("/");
    for part in absolute.components() {
        match part {
            Component::Normal(name) => resolved.push(name),
            Component::ParentDir => _ = resolved.pop(),
            _ => {}
        }
    }
    Ok(resolved)
}

/// 一个实例的归属。监管者逐字比较，两项都相同才接受请求。
pub struct Identity {
    pub role: Role,
    pub entry: String,
    pub pid_file: PathBuf,
}

/// 监管者对命令行请求的应答。
pub struct Answer {
    pub code: i32,
    pub text: String,
}

impl Identity {
    /// 桌面实例固定使用状态目录中的 `client.pid` 或 `server.pid`。
    pub fn desktop(kernel: &Kernel, role: Role, state_dir: &Path) -> Result<Self> {
        let pid_file = resolve(state_dir.join(format!("{}.pid", role.name())))?;
        Ok(Self { role, entry: kernel.entry(role), pid_file })
    }

    /// 命令行请求的正文。监管者比较整段文本，写法不能改变。
    pub fn request(&self, action: &str) -> String {
        json!([self.pid_file.to_string_lossy(), self.entry, action]).to_string()
    }

    /// 向 PID 文件记录的监管者发一条命令行请求。没有监听者时返回 `None`；超时、权限错误等都不能当作
    /// 实例已停止。
    pub async fn ask(&self, pid: u32, action: &str) -> Result<Option<Answer>> {
        let failed = |fault: Fault| Fault::plain(format!("无法联系守护进程 pid={pid}: {fault}"));
        let stream = match instance::connect(&self.pid_file, pid) {
            Ok(stream) => stream,
            Err(error) if instance::is_absent(&error) => return Ok(None),
            Err(error) => return Err(failed(Fault::syscall("connect", &error, ""))),
        };
        let limit = if action == "--stop" { STOP_LIMIT } else { LIMIT };
        let body = exchange(stream, &self.request(action), limit).await.map_err(failed)?;
        match body.split_once(' ') {
            Some((code @ ("0" | "1"), text)) => Ok(Some(Answer { code: i32::from(code == "1"), text: text.into() })),
            _ => Err(Fault::plain("守护进程应答无效")),
        }
    }

    /// 清理没有监听者的记录。
    pub async fn clear(&self, pid: u32) -> Result<()> {
        let running = async || Ok(self.ask(pid, "--status").await?.is_some());
        instance::clear_stale(&self.pid_file, pid, running).await
    }

    /// 确认没有实例在使用这个 PID 文件，并清理失效记录。
    pub async fn take_over(&self) -> Result<()> {
        let Some(pid) = instance::read_pid(&self.pid_file)? else { return Ok(()) };
        if self.ask(pid, "--status").await?.is_some() {
            return Err(Fault::plain(format!("已有守护进程在运行（pid={pid}）。请先停止它")));
        }
        self.clear(pid).await
    }
}

async fn exchange(mut stream: UnixStream, request: &str, limit: Duration) -> Result<String> {
    let late = || Fault::plain("监管通信超时");
    within(LIMIT, stream.write_all(request.as_bytes())).await.ok_or_else(late)??;
    stream.shutdown().await?;
    let mut body = Vec::new();
    while within(limit, stream.read_buf(&mut body)).await.ok_or_else(late)?? > 0 {}
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// 本进程占有的实例。
pub struct Instance {
    pub channel: instance::Channel,
    pub interrupt: Signal,
    pub terminate: Signal,
}

impl Instance {
    pub async fn acquire(identity: &Identity) -> Result<Self> {
        identity.take_over().await?;
        // 先于发布 PID 登记，否则此间到达的信号会直接终止进程，留下失效记录。
        let interrupt = signal(SignalKind::interrupt())?;
        let terminate = signal(SignalKind::terminate())?;
        Ok(Self { channel: instance::Channel::open(&identity.pid_file)?, interrupt, terminate })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn cli_stop_waits_for_the_actual_cleanup_result() {
        let directory = crate::testing::Directory::new("cli-stop");
        let pid = std::process::id();
        let listener = tokio::net::UnixListener::bind(directory.path().join(format!(".wataru-{pid}.sock"))).unwrap();
        let identity = Identity {
            role: Role::Client,
            entry: "/core/client.js".into(),
            pid_file: directory.path().join("client.pid"),
        };
        let supervisor = async {
            let mut stream = listener.accept().await.unwrap().0;
            let mut request = String::new();
            stream.read_to_string(&mut request).await.unwrap();
            assert_eq!(request, identity.request("--stop"));
            wataru_base::clock::sleep(Duration::from_secs(15)).await;
            let _ = stream.write_all("1 未确认回收".as_bytes()).await;
        };
        let (reply, ()) = tokio::join!(identity.ask(pid, "--stop"), supervisor);
        let reply = reply.unwrap().unwrap();
        assert_eq!((reply.code, reply.text.as_str()), (1, "未确认回收"));
    }

    #[test]
    fn paths_are_compared_in_one_lexical_form() {
        for (path, resolved) in [
            ("/a/b/client.pid", "/a/b/client.pid"),
            ("/a//b/./c/../client.pid", "/a/b/client.pid"),
            ("/a/b/", "/a/b"),
            ("/../a", "/a"),
            ("/", "/"),
        ] {
            assert_eq!(resolve(path).unwrap(), Path::new(resolved), "{path}");
        }
        assert_eq!(resolve("x/client.js").unwrap(), env::current_dir().unwrap().join("x/client.js"));
    }

    #[test]
    fn requests_match_the_text_sent_by_older_versions() {
        let identity =
            Identity {
                role: Role::Client, entry: "/内核/client.js".into(), pid_file: "/a \"b\"\\/client.pid".into()
            };
        assert_eq!(identity.request("--stop"), r#"["/a \"b\"\\/client.pid","/内核/client.js","--stop"]"#);
    }
}
