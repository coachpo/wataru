//! 监管者一侧的控制连接：读一条请求，写出应答。
//!
//! 命令行请求以 FIN 结束，桌面请求以换行结束。桌面请求之后的 FIN 表示调用方放弃，两种结束方式不能混用。

use crate::supervisor::Event;
use serde::Serialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    select,
    sync::mpsc,
};
use uuid::Uuid;
use wataru_base::{Fault, clock::within};

/// 控制通信的普通空闲期限。
pub const LIMIT: Duration = Duration::from_secs(8);
/// 停止的应答还要等线路组件的 4.5 秒宽限、守卫失联后的 10 秒进程组回收和实例清理。
pub const STOP_LIMIT: Duration = Duration::from_secs(20);

/// 等待应答的调用方。丢弃即断开，不再应答。
pub struct Caller {
    /// 同时用作转发给入口的请求标识。
    pub id: String,
    replies: mpsc::UnboundedSender<String>,
}

/// 服务一条控制连接：读一条请求交给监管循环，再写出它给的应答。
pub async fn serve(mut stream: UnixStream, events: mpsc::Sender<Event>) {
    let Some((text, open)) = read_request(&mut stream).await else { return };
    let (replies, mut queue) = mpsc::unbounded_channel::<String>();
    let id = Uuid::new_v4().to_string();
    let caller = Caller { id: id.clone(), replies };
    let _ = events.send(Event::Request { text, caller }).await;

    let (mut input, mut output) = stream.split();
    let answer = async {
        while let Some(text) = queue.recv().await {
            output.write_all(text.as_bytes()).await?;
        }
        output.shutdown().await
    };
    if !open {
        let _ = answer.await;
        return;
    }
    let gone = async {
        let mut ignored = [0; 256];
        while input.read(&mut ignored).await.is_ok_and(|count| count > 0) {}
    };
    select! {
        biased;
        // 写失败时等下面的分支确认对端已离开，这次请求同样要撤销。
        Ok(()) = answer => return,
        () = gone => {}
    }
    let _ = events.send(Event::Abandoned(id)).await;
}

/// 读出请求，以及对端是否仍保持写方向。对端出错或长时间没有动静时放弃。
async fn read_request(stream: &mut UnixStream) -> Option<(String, bool)> {
    let mut text = Vec::new();
    let open = loop {
        match within(LIMIT, stream.read_buf(&mut text)).await?.ok()? {
            0 => break false,
            _ if text.ends_with(b"\n") => break true,
            _ => {}
        }
    };
    Some((String::from_utf8_lossy(&text).into_owned(), open))
}

impl Caller {
    fn line(&self, frame: &Value) {
        let _ = self.replies.send(format!("{frame}\n"));
    }

    pub fn progress(&self, data: impl Serialize) {
        self.line(&json!({"progress": data}));
    }

    pub fn succeed(self, data: impl Serialize) {
        self.line(&json!({"data": data}));
    }

    pub fn fail(self, fault: &Fault) {
        let mut error = json!({"code": fault.code(), "message": fault.message});
        if fault.unknown {
            error["unknown"] = true.into();
        }
        if let Some(id) = &fault.route_id {
            error["routeID"] = json!(id);
        }
        self.reject(error);
    }

    /// 转交入口给出的错误。
    pub fn reject(self, error: Value) {
        self.line(&json!({"error": error}));
    }

    /// 命令行请求的应答：一位状态加文字，不带换行。
    pub fn status(self, ready: bool, text: &str) {
        let _ = self.replies.send(format!("{} {text}", u8::from(!ready)));
    }
}

#[cfg(test)]
impl Caller {
    /// 直接观察应答，不经过套接字。
    pub fn observed(id: &str) -> (Self, mpsc::UnboundedReceiver<String>) {
        let (replies, queue) = mpsc::unbounded_channel();
        (Self { id: id.to_owned(), replies }, queue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wataru_base::clock::{Tick, sleep};

    /// 控制连接的客户端一侧，以及监管循环收到的事件。
    fn connect() -> (UnixStream, mpsc::Receiver<Event>) {
        let (client, server) = UnixStream::pair().unwrap();
        let (events, inbox) = mpsc::channel(4);
        tokio::spawn(serve(server, events));
        (client, inbox)
    }

    async fn requested(inbox: &mut mpsc::Receiver<Event>) -> (String, Caller) {
        match inbox.recv().await {
            Some(Event::Request { text, caller }) => (text, caller),
            _ => panic!("没有收到请求"),
        }
    }

    #[tokio::test]
    async fn a_request_ends_with_a_newline_or_with_a_fin() {
        let (mut client, mut inbox) = connect();
        // 在多字节字符中间断开也不影响内容。
        let request = "{\"动作\":1}\n".as_bytes();
        client.write_all(&request[..4]).await.unwrap();
        tokio::task::yield_now().await;
        client.write_all(&request[4..]).await.unwrap();
        let (text, caller) = requested(&mut inbox).await;
        assert_eq!(text.as_bytes(), request);
        caller.progress("一");
        caller.succeed(json!({}));
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        assert_eq!(reply, "{\"progress\":\"一\"}\n{\"data\":{}}\n");

        let (mut client, mut inbox) = connect();
        client.write_all(b"[1]").await.unwrap();
        client.shutdown().await.unwrap();
        let (text, caller) = requested(&mut inbox).await;
        assert_eq!(text, "[1]");
        // 命令行已经关闭写方向，仍要收到应答。
        caller.status(false, "正在停止");
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        assert_eq!(reply, "1 正在停止");
        assert!(inbox.recv().await.is_none());
    }

    #[tokio::test]
    async fn a_desktop_caller_that_leaves_is_reported_once() {
        for half in [true, false] {
            let (mut client, mut inbox) = connect();
            client.write_all(b"{}\n").await.unwrap();
            let (_, caller) = requested(&mut inbox).await;
            if half {
                client.shutdown().await.unwrap();
            } else {
                drop(client);
                // 写入失败不能掩盖对端已经离开。
                caller.progress("无人接收");
            }
            assert!(matches!(inbox.recv().await, Some(Event::Abandoned(id)) if id == caller.id));
            assert!(inbox.recv().await.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_connection_is_dropped_but_a_slow_one_is_served() {
        let (mut client, mut inbox) = connect();
        let started = Tick::now();
        assert!(inbox.recv().await.is_none());
        assert_eq!(started.elapsed(), LIMIT);
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);

        let (mut client, mut inbox) = connect();
        for _ in 0..3 {
            sleep(LIMIT - Duration::from_millis(10)).await;
            client.write_all(b" ").await.unwrap();
        }
        client.write_all(b"\n").await.unwrap();
        assert_eq!(requested(&mut inbox).await.0, "   \n");
    }
}
