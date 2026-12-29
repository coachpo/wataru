//! 角色日志：每行 `<毫秒 UTC> <文本>`，写到标准输出。
//!
//! 日志不能拖慢或中断代理。独立线程负责写出，队列有上限：读端停住时丢弃后续行，
//! 恢复后补记跳过的条数；读端关闭时停止记录，进程继续服务。

use crate::clock::iso_now;
use std::{
    io::{self, Write},
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread,
    time::Duration,
};

/// 被拒连接与握手失败的聚合窗口。
pub const DROP_WINDOW: Duration = Duration::from_secs(10);
/// 尚未写出的字节上限，与原先标准输出流的高水位一致。
const QUEUE_LIMIT: usize = 64 * 1024;

type Skipped = Arc<dyn Fn(u64) + Send + Sync>;

struct Sink {
    lines: mpsc::Sender<Message>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    queued: usize,
    skipped: u64,
    broken: bool,
    report: Option<Skipped>,
}

impl State {
    fn skip(&mut self) -> bool {
        if self.broken {
            return true;
        }
        if self.queued < QUEUE_LIMIT && self.skipped == 0 {
            return false;
        }
        self.skipped += 1;
        true
    }
}

enum Message {
    Line(String),
    Flush(mpsc::Sender<()>),
}

fn sink() -> &'static Sink {
    static SINK: OnceLock<Arc<Sink>> = OnceLock::new();
    SINK.get_or_init(|| {
        let (sink, queue) = Sink::channel();
        let writer = sink.clone();
        thread::Builder::new()
            .name("log".into())
            .spawn(move || {
                if writer.write_lines(queue, io::stdout()).is_err() {
                    writer.state.lock().expect("日志状态锁").broken = true;
                }
            })
            .expect("无法启动日志线程");
        sink
    })
}

impl Sink {
    fn channel() -> (Arc<Self>, mpsc::Receiver<Message>) {
        let (lines, queue) = mpsc::channel();
        (Arc::new(Self { lines, state: Mutex::default() }), queue)
    }

    fn on_skipped(&self, report: impl Fn(u64) + Send + Sync + 'static) {
        self.state.lock().expect("日志状态锁").report = Some(Arc::new(report));
    }

    fn log(&self, message: impl std::fmt::Display) {
        // 拥塞时不做格式化。Display 在锁外运行，入队时须以此刻的水位为准。
        if self.state.lock().expect("日志状态锁").skip() {
            return;
        }
        let line = format!("{} {message}\n", iso_now());
        let mut state = self.state.lock().expect("日志状态锁");
        if !state.skip() {
            state.queued += line.len();
            let _ = self.lines.send(Message::Line(line));
        }
    }

    fn written(&self, bytes: usize) -> Option<(u64, Option<Skipped>)> {
        let mut state = self.state.lock().expect("日志状态锁");
        state.queued -= bytes;
        // 完全排空与取走跳过的条数是同一次状态转换，下一轮积压不能改写这份报告。
        if state.queued != 0 || state.skipped == 0 {
            return None;
        }
        Some((std::mem::take(&mut state.skipped), state.report.clone()))
    }

    fn write_lines(&self, queue: impl IntoIterator<Item = Message>, mut out: impl Write) -> io::Result<()> {
        for message in queue {
            match message {
                Message::Line(line) => {
                    out.write_all(line.as_bytes())?;
                    out.flush()?;
                    if let Some((count, report)) = self.written(line.len()) {
                        if let Some(report) = report {
                            report(count);
                        }
                        // 直接写出，不能让下一轮背压把补记本身也当作一条丢弃。
                        writeln!(out, "{} 日志输出恢复，背压期间跳过 {count} 条", iso_now())?;
                        out.flush()?;
                    }
                }
                Message::Flush(done) => {
                    let _ = done.send(());
                }
            }
        }
        Ok(())
    }
}

pub fn log(message: impl std::fmt::Display) {
    sink().log(message);
}

/// 等待已入队的日志写出。只在退出前使用，读端停住时不能无限等待。
pub fn flush() {
    let (done, wait) = mpsc::channel();
    if sink().lines.send(Message::Flush(done)).is_ok() {
        let _ = wait.recv_timeout(Duration::from_millis(500));
    }
}

/// 记录致命错误并以 1 退出，由监管者决定是否重启。
pub fn fail(message: impl std::fmt::Display) -> ! {
    flush();
    let _ = writeln!(io::stderr(), "{} 错误: {message}", iso_now());
    std::process::exit(1);
}

pub fn exit(code: i32) -> ! {
    flush();
    std::process::exit(code);
}

/// 日志因背压被丢弃后，在恢复时收到条数。
pub fn on_skipped(report: impl Fn(u64) + Send + Sync + 'static) {
    sink().on_skipped(report);
}

/// 任务内的 panic 默认只结束该任务，会掩盖故障。统一记录后退出，保持“出错即由监管者重启”。
pub fn guard_panics() {
    std::panic::set_hook(Box::new(|info| fail(format_args!("未捕获异常: {info}"))));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_producer_must_recheck_capacity_after_formatting() {
        let (sink, queue) = Sink::channel();
        let (report, counts) = mpsc::channel();
        sink.on_skipped(move |count| report.send(count).unwrap());
        let message = std::fmt::from_fn(|f| {
            sink.log("x".repeat(QUEUE_LIMIT));
            f.write_str("late")
        });
        sink.log(message);
        sink.write_lines(queue.try_iter(), io::sink()).unwrap();
        assert_eq!(counts.try_iter().collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn a_partial_drain_does_not_end_the_gap() {
        let (sink, queue) = Sink::channel();
        let (report, counts) = mpsc::channel();
        sink.on_skipped(move |count| report.send(count).unwrap());
        sink.log("x".repeat(QUEUE_LIMIT / 2));
        sink.log("y".repeat(QUEUE_LIMIT / 2));
        sink.log("dropped");
        let first = queue.try_recv().unwrap();
        let mut bytes = vec![];
        sink.write_lines([first], &mut bytes).unwrap();
        sink.log("still dropped");
        sink.write_lines(queue.try_iter(), &mut bytes).unwrap();
        sink.log("last");
        sink.write_lines(queue.try_iter(), &mut bytes).unwrap();
        assert_eq!(counts.try_iter().collect::<Vec<_>>(), [2]);
        assert!(bytes.ends_with(b" last\n"));
    }

    #[test]
    fn a_new_burst_during_recovery_cannot_drop_or_recount_the_summary() {
        let (sink, queue) = Sink::channel();
        let (report, counts) = mpsc::channel();
        let next = Arc::downgrade(&sink);
        sink.on_skipped(move |count| {
            report.send(count).unwrap();
            if count == 1 {
                let sink = next.upgrade().unwrap();
                sink.log("y".repeat(QUEUE_LIMIT));
                sink.log("dropped");
                sink.log("also dropped");
            }
        });
        sink.log("x".repeat(QUEUE_LIMIT));
        sink.log("dropped");
        let mut bytes = vec![];
        sink.write_lines(queue.try_iter(), &mut bytes).unwrap();
        assert_eq!(counts.try_iter().collect::<Vec<_>>(), [1, 2]);
        let text = String::from_utf8(bytes).unwrap();
        let entries = text.lines().map(|line| line.split_once(' ').unwrap().1).collect::<Vec<_>>();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[1], "日志输出恢复，背压期间跳过 1 条");
        assert_eq!(entries[3], "日志输出恢复，背压期间跳过 2 条");
    }
}
