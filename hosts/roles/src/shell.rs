//! 两个角色共用的外壳：与监管者的通道、就绪通告、事件转发和停机。

use serde_json::{Value, json};
use std::{net::SocketAddr, time::Duration};
use wataru_base::{
    Fault, Result,
    clock::within,
    events::{Notice, Subscription, event},
    listener::address_text,
    log::log,
};
use wataru_process::{
    Signals,
    ipc::{self, Receiver, Sender},
    log::{exit, fail, guard_panics, on_skipped},
    raise_file_limit, startup,
};

/// 停机时留给会话收尾的时间。监管者在 5 秒后强制结束进程。
const FAREWELL: Duration = Duration::from_secs(3);

/// 在新的运行时里执行一个角色，直到进程结束。
pub fn run(role: impl Future<Output = Result<()>>) -> ! {
    raise_file_limit();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build();
    match runtime.unwrap_or_else(|error| fail(error)).block_on(role) {
        Ok(()) => exit(0),
        Err(fault) => fail(fault),
    }
}

/// 父进程的通道。直接在终端运行时没有。
#[derive(Clone)]
pub struct Parent {
    pub sender: Sender,
    /// 父进程断开即退出，否则只是得不到通知。
    pub supervised: bool,
    /// 父进程是控制台的监管者，会索取状态和事件。
    pub desktop: bool,
}

impl Parent {
    /// 取得父进程传入的通道。须在派生任何子进程之前调用。
    pub fn inherited() -> Option<(Self, Receiver)> {
        let enabled = |name| std::env::var_os(name).is_some_and(|value| value == "1");
        let (sender, receiver) = ipc::inherited()?.ok()?;
        let supervised = enabled("WATARU_SUPERVISED");
        let desktop = supervised && enabled("WATARU_DESKTOP");
        Some((Self { sender, supervised, desktop }, receiver))
    }

    /// 启动失败：监管者据此区分端口占用、配置错误等原因，不解析日志。
    pub async fn startup_failed(&self, fault: &Fault) {
        let code = if fault.code().is_empty() { "ERR_CONFIG" } else { fault.code() };
        self.sender.send(&json!({"type": "startupError", "code": code}));
        self.sender.flushed().await;
    }

    /// 已就绪。监管者、Linux 管理器和测试都以它为准，不解析日志。
    pub fn listening(&self, host: &str, address: &SocketAddr) {
        self.sender.send(&json!({
            "type": "listening", "host": host, "port": address.port(),
            "boundAddress": address_text(address),
            "boundFamily": if address.is_ipv6() { "IPv6" } else { "IPv4" },
        }));
    }

    pub fn event(&self, event: &wataru_base::events::Event) {
        self.sender.send(&json!({"type": "event", "event": event}));
    }

    /// 动作的结果。错误没有码时记为 `code`。
    pub fn answer(&self, id: &str, result: Result<Value>, code: &str) {
        self.sender.send(&match result {
            Ok(data) => json!({"type": "updated", "id": id, "data": data}),
            Err(fault) => {
                let code = if fault.code().is_empty() { code } else { fault.code() };
                let error = json!({
                    "code": code, "message": fault.to_string(), "field": fault.field, "routeID": fault.route_id,
                });
                json!({"type": "updated", "id": id, "error": event(error)})
            }
        });
    }

    /// 把引擎的记录转交给监管者，直到引擎释放。
    ///
    /// 事件只用于展示和归因，不能影响转发：通道拥塞时先不读，积压由订阅丢弃，恢复后补记丢失的条数。
    pub async fn forward(self, mut events: Subscription, source: &'static str) {
        while let Some(notice) = events.next().await {
            match notice {
                Notice::Event(event) => self.event(&event),
                Notice::Skipped(count) => self.event(&event(json!({
                    "source": source, "level": "WARN", "kind": "event.gap", "message": "部分事件记录缺失",
                    "count": count,
                }))),
            }
            if self.sender.congested() {
                self.sender.flushed().await;
            }
        }
    }

    /// 日志因背压丢弃时也告诉监管者。
    pub fn report_skipped_logs(&self, source: &'static str) {
        let this = self.clone();
        on_skipped(move |count| {
            this.event(&event(json!({
                "source": source, "level": "WARN", "kind": "log.gap", "message": "日志背压期间部分输出被跳过",
                "count": count,
            })));
        });
    }
}

/// 启动期间监管者断开时放弃启动，返回 `None`。`parent` 为空表示直接在终端运行。
pub async fn started<T>(parent: Option<&mut (Parent, Receiver)>, start: impl Future<Output = T>) -> Option<T> {
    match parent {
        Some((parent, messages)) => startup(parent.supervised, Some(messages), start).await,
        None => Some(start.await),
    }
}

/// 等到需要停机，再用 `stop` 收尾。`parent` 在父进程断开时完成。
pub async fn until_stopped(
    signals: Signals,
    parent: Option<impl Future<Output = ()>>,
    stop: impl Future<Output = ()>,
) -> Result<()> {
    let reason = signals.stop_requested(parent).await;
    log(format_args!("收到 {reason}，正在关闭…"));
    within(FAREWELL, stop).await;
    Ok(())
}

/// 任务内的 panic 视为整个角色出错，由监管者重启。
pub fn guard() {
    guard_panics();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixStream,
    };
    use wataru_base::events::Publisher;

    /// 监管者停止读取期间事件只会丢失，不会无限积压。每次拥塞各自补记丢失的条数，写在之后的事件之前。
    #[tokio::test]
    async fn a_congested_channel_loses_events_but_never_the_count() {
        const TOTAL: u64 = 20_000;
        let ((sender, _receiver), peer) = ipc::pair().unwrap();
        let publisher = Publisher::default();
        let parent = Parent { sender, supervised: true, desktop: true };
        tokio::spawn(parent.forward(publisher.subscribe(), "client"));
        for index in 0..TOTAL {
            publisher.publish(event(json!({"kind": "test", "index": index, "message": "x".repeat(200)})));
            if index % 100 == 0 {
                tokio::task::yield_now().await;
            }
        }
        drop(publisher);
        let read = move || {
            let (mut delivered, mut lost) = (0, 0);
            for line in BufReader::new(UnixStream::from(peer)).lines() {
                let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
                match message["event"]["kind"].as_str() {
                    Some("event.gap") => lost += message["event"]["count"].as_u64().unwrap(),
                    _ => {
                        assert_eq!(message["event"]["index"], delivered + lost);
                        delivered += 1;
                    }
                }
            }
            (delivered, lost)
        };
        let (delivered, lost) = tokio::task::spawn_blocking(read).await.unwrap();
        assert!(delivered > 0 && lost > 0, "{delivered} {lost}");
        assert_eq!(delivered + lost, TOTAL);
    }
}
