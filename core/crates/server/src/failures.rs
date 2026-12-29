//! 握手失败日志。扫描和误连可能很密集，按窗口和阶段聚合，避免最后一条错误掩盖其他阶段。

use std::sync::{Arc, Mutex};
use wataru_base::{
    Fault,
    clock::sleep,
    fault::TIMED_OUT,
    log::{DROP_WINDOW, log},
    tasks,
};
use wataru_tls::HANDSHAKE_TIMED_OUT;

#[derive(Clone, Default)]
pub struct Failures(Arc<Mutex<Vec<Bucket>>>);

struct Bucket {
    stage: &'static str,
    count: u32,
    timeouts: u32,
    last: String,
}

impl Failures {
    pub fn record(&self, stage: &'static str, fault: &Fault, peer: &str) {
        let mut buckets = self.0.lock().expect("握手失败锁");
        if buckets.is_empty() {
            let this = self.clone();
            tasks::spawn(async move {
                sleep(DROP_WINDOW).await;
                this.report();
            });
        }
        let index = buckets.iter().position(|bucket| bucket.stage == stage).unwrap_or_else(|| {
            buckets.push(Bucket { stage, count: 0, timeouts: 0, last: String::new() });
            buckets.len() - 1
        });
        let bucket = &mut buckets[index];
        bucket.count += 1;
        bucket.timeouts += u32::from(fault.is(TIMED_OUT) || fault.is(HANDSHAKE_TIMED_OUT));
        bucket.last = format!("{peer}: {fault}");
    }

    fn report(&self) {
        for Bucket { stage, count, timeouts, last } in std::mem::take(&mut *self.0.lock().expect("握手失败锁")) {
            log(format_args!("握手失败 [{stage}] {count} 次，其中超时 {timeouts} 次（最近一次: {last}）"));
        }
    }
}
