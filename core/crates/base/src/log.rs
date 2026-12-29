//! 内核的文字日志。
//!
//! 内核不决定日志写到哪里：宿主安装接收者之前全部丢弃，也不格式化。结构化的状态和事件另由各引擎提供，
//! 不要从日志文本反推。

use std::{fmt::Display, sync::OnceLock, time::Duration};

/// 被拒连接与握手失败的聚合窗口。
pub const DROP_WINDOW: Duration = Duration::from_secs(10);

type Sink = Box<dyn Fn(&dyn Display) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();

/// 安装接收者，由整个进程共用。只有首次有效，返回是否生效。接收者在记录日志的线程上执行，不能阻塞。
pub fn install(sink: impl Fn(&dyn Display) + Send + Sync + 'static) -> bool {
    SINK.set(Box::new(sink)).is_ok()
}

pub fn log(message: impl Display) {
    if let Some(sink) = SINK.get() {
        sink(&message);
    }
}
