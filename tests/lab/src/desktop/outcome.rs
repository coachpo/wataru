//! 供其他语言的测试启动的夹具：用当前目录里的文件通告进展，用退出状态报告结果。

use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    panic,
    path::Path,
    process::exit,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    thread,
    time::Duration,
};
use tokio::{
    signal::unix::{SignalKind, signal},
    time::{Instant, sleep},
};
use twinferry_lab::{PATIENCE, console::Console};

/// 有断言失败过。
static FAILED: AtomicBool = AtomicBool::new(false);

/// 夹具独占一个空目录。后台任务里的断言失败默认只结束那个任务，这里记下来，最后体现在退出状态上。
pub fn begin() {
    let mut entries = fs::read_dir(".").expect("读取当前目录");
    assert!(entries.next().is_none(), "夹具需要独立的空目录");
    let report = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        report(info);
        FAILED.store(true, Relaxed);
        // 主任务失败时没有别处负责退出，运行时还会一直等待标准输入。
        if thread::current().name() == Some("main") {
            exit(1);
        }
    }));
}

/// 已经有断言失败，不必再等其余条件成立。
pub fn failed() -> bool {
    FAILED.load(Relaxed)
}

/// 以失败状态退出，除非已经正常收尾并且没有断言失败。
pub fn finish(completed: bool) -> ! {
    if !completed {
        eprintln!("夹具没有正常收尾");
    }
    exit(i32::from(!completed || failed()))
}

/// 记下一件只应发生一次的事。
pub fn mark(name: &str) {
    write(name, "");
}

pub fn write(name: &str, content: &str) {
    let mut file =
        OpenOptions::new().write(true).create_new(true).open(name).unwrap_or_else(|_| panic!("{name} 重复出现"));
    file.write_all(content.as_bytes()).expect("写入文件");
}

/// 公布 `<name>.json`。测试看到它时内容已经完整。
pub fn publish(name: &str, value: &Value) {
    let partial = format!("{name}.tmp");
    write(&partial, &value.to_string());
    fs::rename(partial, format!("{name}.json")).expect("公布文件");
}

pub async fn terminated() {
    signal(SignalKind::terminate()).expect("登记 SIGTERM").recv().await;
}

/// 停止状态目录里仍在运行的后台实例，直到确认已经没有。
///
/// 测试可能停在启动或停止的途中，实例会在查询与停止之间改变状态，此时的拒绝不表示它不需要回收。监管者
/// 逐字核对内核所在的目录和状态目录，两个路径的写法须与启动实例的一方相同。
pub async fn reclaim(core: &Path, state: &Path) {
    let mut console = Console::open(core, state);
    let deadline = Instant::now() + PATIENCE;
    loop {
        let mut reply = console.send("snapshot", json!({})).await;
        if reply["data"]["state"] == "absent" {
            break;
        }
        if reply["outcome"] == "succeeded" {
            reply = console.send("stop", json!({"expected": reply["data"]})).await;
        }
        assert!(Instant::now() < deadline, "后台实例没有停止：{reply}");
        sleep(Duration::from_millis(20)).await;
    }
    console.close().await;
}
