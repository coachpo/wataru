//! 一条请求的响应。前面的响应写完之前在这里排队。

use bytes::BytesMut;
use std::{
    mem,
    sync::{Mutex, MutexGuard},
    time::Duration,
};
use tokio::sync::Notify;
use wataru_base::{
    Result,
    clock::{Tick, Timer},
};
use wataru_http1::{CONTINUE, error_response};
use wataru_tunnel::Tcp;

/// 排队的字节达到此值就停读对应的上游。
pub const BUFFER: usize = 64 * 1024;

/// 响应写完之后如何处理连接。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// 接着写下一条响应。
    Next,
    /// 正常关闭。
    Close,
    /// 响应不完整，以 RST 关闭。正文可能靠关闭连接定界，FIN 会让应用把前缀当成完整内容。
    Reset,
}

pub struct Reply {
    state: Mutex<State>,
    changed: Notify,
}

struct State {
    /// 已经编码、尚未写出的字节。
    pending: BytesMut,
    /// 已排入 100 Continue，尚未收到第一段正文或正文结束。
    awaiting_upload: bool,
    /// 源站的响应头已经排入，不能再换成入口自己的应答。
    started: bool,
    end: Option<End>,
    /// 前面的响应都已写完。
    current: bool,
    written: bool,
    /// 这条请求最近一次有进展的时间。
    moved: Tick,
}

impl State {
    /// 已收全、排满或等待应用收到 100 Continue，只有等前面的响应写完才能继续。
    fn waiting_for_turn(&self) -> bool {
        !self.current && (self.awaiting_upload || self.end.is_some() || self.pending.len() >= BUFFER)
    }
}

impl Reply {
    pub fn new() -> Self {
        let state = State {
            pending: BytesMut::new(),
            awaiting_upload: false,
            started: false,
            end: None,
            current: false,
            written: false,
            moved: Tick::now(),
        };
        Self { state: Mutex::new(state), changed: Notify::new() }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("响应状态锁")
    }

    fn update<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let value = {
            let mut state = self.state();
            state.moved = Tick::now();
            change(&mut state)
        };
        self.changed.notify_waiters();
        value
    }

    async fn until<T>(&self, pick: impl Fn(&mut State) -> Option<T>) -> T {
        loop {
            let changed = self.changed.notified();
            if let Some(value) = pick(&mut self.state()) {
                return value;
            }
            changed.await;
        }
    }

    /// 上传或源站的数据有进展。
    pub fn touch(&self) {
        self.state().moved = Tick::now();
    }

    pub fn invite(&self) {
        self.update(|state| {
            state.pending.extend_from_slice(CONTINUE);
            state.awaiting_upload = true;
        });
    }

    /// 应用已经开始上传或结束了正文，即使邀请还没写出也不再等待它。
    pub fn uploaded(&self) {
        let mut state = self.state();
        state.awaiting_upload = false;
        state.moved = Tick::now();
    }

    /// 排入一段响应。
    pub fn push(&self, write: impl FnOnce(&mut BytesMut)) {
        self.update(|state| write(&mut state.pending));
    }

    /// 源站响应头成功排入后才算开始，无法转发时仍可改回网关错误。
    pub fn start<T>(&self, write: impl FnOnce(&mut BytesMut) -> Result<T>) -> Result<T> {
        self.update(|state| {
            let result = write(&mut state.pending)?;
            state.started = true;
            Ok(result)
        })
    }

    /// 等到可以继续排入。
    pub async fn room(&self) {
        self.until(|state| (state.pending.len() < BUFFER).then_some(())).await;
    }

    /// 响应已经全部排入。
    pub fn finish(&self, end: End) {
        self.update(|state| state.end = Some(end));
    }

    /// 得不到完整的响应。响应头还没排入时改由入口应答，否则写完已有的部分再复位。
    pub fn fail(&self, status: u16) {
        self.update(|state| {
            state.end = Some(if state.started {
                End::Reset
            } else {
                state.pending.extend_from_slice(error_response(status));
                End::Close
            });
        });
    }

    /// 应用正在接收这条响应，只能中断连接，不能再改写内容。
    pub fn is_exposed(&self) -> bool {
        let state = self.state();
        state.current && state.started
    }

    pub fn is_written(&self) -> bool {
        self.state().written
    }

    pub async fn written(&self) {
        self.until(|state| state.written.then_some(())).await;
    }

    /// 持续 `limit` 没有进展时返回。
    pub async fn stalled(&self, limit: Duration) {
        let mut timer = Timer::after(limit);
        loop {
            timer.expired().await;
            let left = {
                let state = self.state();
                if state.waiting_for_turn() { limit } else { limit.saturating_sub(state.moved.elapsed()) }
            };
            if left.is_zero() {
                return;
            }
            timer.reset(left);
        }
    }

    fn take_turn(&self) {
        let mut state = self.state();
        if state.waiting_for_turn() {
            state.moved = Tick::now();
        }
        state.current = true;
    }

    /// 前面的响应都已写完，把这一条写给应用。
    pub async fn write_to(&self, tcp: &Tcp) -> Result<End> {
        self.take_turn();
        loop {
            let next = self.until(|state| match state.end {
                _ if !state.pending.is_empty() => Some(Ok(mem::take(&mut state.pending))),
                end => end.map(Err),
            });
            let data = match next.await {
                Ok(data) => data.freeze(),
                Err(end) => {
                    self.update(|state| state.written = true);
                    return Ok(end);
                }
            };
            self.changed.notify_waiters();
            tcp.write_with_progress(data, None, || self.touch()).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::AsyncReadExt,
        net::{TcpListener, TcpStream},
    };

    /// 源站的数据早已收全，应用慢慢地读。只要还在读就不算停住。
    #[tokio::test]
    async fn a_slow_reader_keeps_the_response_alive() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, local) = tokio::join!(TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
        let (mut app, tcp) = (app.unwrap(), Tcp::new(local.unwrap().0));
        let limit = Duration::from_secs(3);
        let reply = Reply::new();
        // 远大于两端内核能缓冲的长度。
        reply.push(|out| out.resize(40 << 20, 7));
        reply.finish(End::Next);
        let started = Tick::now();
        let reading = async {
            let mut part = vec![0; 4 << 20];
            while app.read_exact(&mut part).await.is_ok() {
                tokio::time::sleep(limit / 4).await;
            }
        };
        tokio::select! {
            end = reply.write_to(&tcp) => assert_eq!(end, Ok(End::Next)),
            () = reply.stalled(limit) => panic!("应用一直在读"),
            () = reading => unreachable!("响应还没有写完"),
        }
        assert!(started.elapsed() > limit);
    }

    mod limits {
        use super::*;

        const LIMIT: Duration = Duration::from_secs(10);

        /// `stalled` 返回之前经过的时间。
        async fn expiry(reply: &Reply) -> Duration {
            let started = Tick::now();
            reply.stalled(LIMIT).await;
            started.elapsed()
        }

        #[tokio::test(start_paused = true)]
        async fn progress_restarts_the_limit() {
            let reply = Reply::new();
            assert_eq!(expiry(&reply).await, LIMIT);
            let progress = async {
                for _ in 0..5 {
                    tokio::time::sleep(LIMIT * 3 / 4).await;
                    reply.touch();
                }
            };
            assert_eq!(tokio::join!(expiry(&reply), progress).0, LIMIT * 3 / 4 * 5 + LIMIT);
        }

        #[tokio::test(start_paused = true)]
        async fn only_a_response_that_cannot_move_waits_without_a_limit() {
            for waiting in [true, false] {
                for blocked in [true, false] {
                    let reply = Reply::new();
                    reply.push(|out| out.resize(if blocked { BUFFER } else { BUFFER - 1 }, 0));
                    if !waiting {
                        reply.take_turn();
                    }
                    let expired = tokio::time::timeout(LIMIT * 20, reply.stalled(LIMIT)).await.is_ok();
                    assert_eq!(expired, !(waiting && blocked));
                    if !expired {
                        // 轮到它之后重新计满一个期限。
                        let turn = async {
                            tokio::time::sleep(LIMIT * 5 / 2).await;
                            reply.take_turn();
                        };
                        assert_eq!(tokio::join!(expiry(&reply), turn).0, LIMIT * 7 / 2);
                    }
                }
            }
            let reply = Reply::new();
            reply.finish(End::Next);
            assert!(tokio::time::timeout(LIMIT * 20, reply.stalled(LIMIT)).await.is_err());
        }
    }
}
