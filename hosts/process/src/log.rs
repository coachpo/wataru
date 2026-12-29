//! 角色日志：每行 `<毫秒 UTC> <文本>`，写到标准输出。
//!
//! 日志不能拖慢或中断代理。独立线程负责写出，队列有上限：读端停住时丢弃后续行，
//! 恢复后补记跳过的条数；读端关闭时停止记录，进程继续服务。

use std::{
    io::{self, Write},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use wataru_base::clock::iso_now;

/// 尚未写出的字节上限，与原先标准输出流的高水位一致。
const QUEUE_LIMIT: usize = 64 * 1024;

type Skipped = Box<dyn Fn(u64) + Send + Sync>;

struct Sink {
    lines: mpsc::Sender<Message>,
    queued: AtomicUsize,
    skipped: AtomicU64,
    broken: AtomicBool,
}

enum Message {
    Line(String),
    Flush(mpsc::Sender<()>),
}

static SKIPPED: Mutex<Option<Skipped>> = Mutex::new(None);

fn sink() -> &'static Sink {
    static SINK: OnceLock<Sink> = OnceLock::new();
    static WRITER: OnceLock<()> = OnceLock::new();
    let mut receiver = None;
    let sink = SINK.get_or_init(|| {
        let (lines, queue) = mpsc::channel();
        receiver = Some(queue);
        Sink { lines, queued: AtomicUsize::new(0), skipped: AtomicU64::new(0), broken: AtomicBool::new(false) }
    });
    if let Some(queue) = receiver {
        WRITER.get_or_init(|| {
            thread::Builder::new()
                .name("log".into())
                .spawn(move || write_lines(sink, &queue))
                .expect("无法启动日志线程");
        });
    }
    sink
}

fn write_lines(sink: &'static Sink, queue: &mpsc::Receiver<Message>) {
    let mut out = io::stdout();
    for message in queue {
        match message {
            Message::Line(line) => {
                if !sink.broken.load(Ordering::Relaxed)
                    && out.write_all(line.as_bytes()).and_then(|()| out.flush()).is_err()
                {
                    sink.broken.store(true, Ordering::Relaxed);
                }
                // 队列完全排空才算恢复，避免在临界水位反复丢弃和补记。
                if sink.queued.fetch_sub(line.len(), Ordering::AcqRel) == line.len() {
                    let count = sink.skipped.swap(0, Ordering::AcqRel);
                    if count > 0 {
                        if let Some(report) = &*SKIPPED.lock().expect("日志回调锁") {
                            report(count);
                        }
                        write(&format_args!("日志输出恢复，背压期间跳过 {count} 条"));
                    }
                }
            }
            Message::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// 让内核和宿主的日志都写到标准输出。重复调用没有作用。
pub fn install() {
    wataru_base::log::install(|message| write(message));
}

fn write(message: &dyn std::fmt::Display) {
    let sink = sink();
    if sink.broken.load(Ordering::Relaxed) {
        return;
    }
    if sink.skipped.load(Ordering::Acquire) > 0 || sink.queued.load(Ordering::Acquire) >= QUEUE_LIMIT {
        sink.skipped.fetch_add(1, Ordering::AcqRel);
        // 写线程可能刚好在两次读取之间排空了队列，此时不会再有人补记，由这里收尾。
        if sink.queued.load(Ordering::Acquire) > 0 {
            return;
        }
        sink.skipped.store(0, Ordering::Release);
    }
    let line = format!("{} {message}\n", iso_now());
    sink.queued.fetch_add(line.len(), Ordering::AcqRel);
    let _ = sink.lines.send(Message::Line(line));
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
    *SKIPPED.lock().expect("日志回调锁") = Some(Box::new(report));
}

/// 任务内的 panic 默认只结束该任务，会掩盖故障。统一记录后退出，保持“出错即由监管者重启”。
pub fn guard_panics() {
    std::panic::set_hook(Box::new(|info| fail(format_args!("未捕获异常: {info}"))));
}
