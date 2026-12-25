//! 计入系统睡眠的单调时间与定时器。
//!
//! macOS 上 `std::time::Instant` 和 tokio 的定时器在睡眠期间停走。登录期限、隧道静默检测和
//! 缓存到期都要把睡眠算进去：唤醒后应当立刻发现失效的隧道，而不是再等一个完整期限。
//! Linux 的 `CLOCK_MONOTONIC` 没有这个差别，直接使用 tokio 的时钟，测试可以暂停它。

use pin_project_lite::pin_project;
use std::{
    future::{Future, poll_fn},
    pin::Pin,
    task::{Context, Poll, ready},
    time::{Duration, SystemTime},
};
use time::{OffsetDateTime, macros::format_description};

pub use imp::Tick;

/// 可重设的定时器。到期后保持到期状态，直到再次 `reset`。
pub struct Timer {
    deadline: Tick,
    sleep: Pin<Box<tokio::time::Sleep>>,
    wake: imp::Wake,
}

impl Timer {
    pub fn after(delay: Duration) -> Self {
        Self { deadline: Tick::now() + delay, sleep: Box::pin(tokio::time::sleep(delay)), wake: imp::Wake::new() }
    }

    pub fn reset(&mut self, delay: Duration) {
        self.deadline = Tick::now() + delay;
        self.sleep.as_mut().reset(tokio::time::Instant::now() + delay);
    }

    pub fn deadline(&self) -> Tick {
        self.deadline
    }

    pub fn poll_expired(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        loop {
            let left = self.deadline.saturating_since(Tick::now());
            if left.is_zero() {
                return Poll::Ready(());
            }
            // 唤醒后剩余时间会一次减少很多，按新的剩余时间重排底层定时器。
            if self.wake.poll_changed(cx) {
                self.sleep.as_mut().reset(tokio::time::Instant::now() + left);
            }
            ready!(self.sleep.as_mut().poll(cx));
            let left = self.deadline.saturating_since(Tick::now());
            if !left.is_zero() {
                self.sleep.as_mut().reset(tokio::time::Instant::now() + left);
            }
        }
    }

    pub async fn expired(&mut self) {
        poll_fn(|cx| self.poll_expired(cx)).await;
    }
}

pub async fn sleep(delay: Duration) {
    Timer::after(delay).expired().await;
}

/// 期限到返回 `None`，从调用时算起。结果与期限同时就绪时以结果为准：进程停顿恢复后不能误杀已经完成的工作。
pub fn within<F: Future>(limit: Duration, work: F) -> Within<F> {
    Within { work, timer: Timer::after(limit) }
}

pin_project! {
    /// [`within`] 返回的 future。
    pub struct Within<F> {
        #[pin]
        work: F,
        timer: Timer,
    }
}

impl<F: Future> Future for Within<F> {
    type Output = Option<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        if let Poll::Ready(value) = this.work.poll(cx) {
            return Poll::Ready(Some(value));
        }
        this.timer.poll_expired(cx).map(|()| None)
    }
}

/// 毫秒精度的 UTC 时间，例如 `2026-12-25T04:40:36.123Z`。日志、事件和控制快照共用。
pub fn iso(at: SystemTime) -> String {
    let format = format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");
    OffsetDateTime::from(at).format(&format).expect("固定格式可以表示系统时间")
}

pub fn iso_now() -> String {
    iso(SystemTime::now())
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use std::{ops::Add, task::Context, time::Duration};
    use tokio::time::Instant;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    pub struct Tick(Instant);

    impl Tick {
        pub fn now() -> Self {
            Self(Instant::now())
        }

        pub fn saturating_since(self, earlier: Self) -> Duration {
            self.0.saturating_duration_since(earlier.0)
        }

        pub fn elapsed(self) -> Duration {
            Self::now().saturating_since(self)
        }
    }

    impl Add<Duration> for Tick {
        type Output = Self;

        fn add(self, delay: Duration) -> Self {
            Self(self.0 + delay)
        }
    }

    /// 时钟不会跳变，不需要唤醒检测。
    pub struct Wake;

    impl Wake {
        pub fn new() -> Self {
            Self
        }

        pub fn poll_changed(&mut self, _: &mut Context<'_>) -> bool {
            false
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::{
        future::Future,
        ops::Add,
        pin::Pin,
        sync::{Arc, OnceLock},
        task::Context,
        time::{Duration, Instant},
    };
    use tokio::sync::Notify;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    pub struct Tick(Duration);

    impl Tick {
        pub fn now() -> Self {
            // CLOCK_MONOTONIC_RAW 计入睡眠，也不受网络校时影响。
            let mut value = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: 指针指向本地有效的 timespec，时钟编号是系统常量。
            let status = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut value) };
            assert_eq!(status, 0, "系统单调时钟不可用");
            Self(Duration::new(value.tv_sec as u64, value.tv_nsec as u32))
        }

        pub fn saturating_since(self, earlier: Self) -> Duration {
            self.0.saturating_sub(earlier.0)
        }

        pub fn elapsed(self) -> Duration {
            Self::now().saturating_since(self)
        }
    }

    impl Add<Duration> for Tick {
        type Output = Self;

        fn add(self, delay: Duration) -> Self {
            Self(self.0 + delay)
        }
    }

    const CHECK: Duration = Duration::from_secs(1);

    /// 进程内共用一个检测线程：两种时钟的差值增大，说明刚从睡眠中恢复。
    fn wakes() -> &'static Arc<Notify> {
        static WAKES: OnceLock<Arc<Notify>> = OnceLock::new();
        WAKES.get_or_init(|| {
            let notify = Arc::new(Notify::new());
            let signal = notify.clone();
            std::thread::Builder::new()
                .name("wake-check".into())
                .spawn(move || {
                    let (mut awake, mut wall) = (Instant::now(), Tick::now());
                    loop {
                        std::thread::sleep(CHECK);
                        let (awake_now, wall_now) = (Instant::now(), Tick::now());
                        let slept = wall_now.saturating_since(wall).saturating_sub(awake_now - awake);
                        if slept > CHECK {
                            signal.notify_waiters();
                        }
                        (awake, wall) = (awake_now, wall_now);
                    }
                })
                .expect("无法启动唤醒检测线程");
            notify
        })
    }

    pub struct Wake(Pin<Box<dyn Future<Output = ()> + Send + Sync>>);

    impl Wake {
        pub fn new() -> Self {
            let notify = wakes().clone();
            Self(Box::pin(async move { notify.notified().await }))
        }

        pub fn poll_changed(&mut self, cx: &mut Context<'_>) -> bool {
            let mut changed = false;
            while self.0.as_mut().poll(cx).is_ready() {
                changed = true;
                *self = Self::new();
            }
            changed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_timer_can_be_pushed_back_before_it_expires() {
        let started = Tick::now();
        let mut timer = Timer::after(Duration::from_millis(100));
        assert!(within(Duration::from_millis(60), timer.expired()).await.is_none());
        timer.reset(Duration::from_millis(100));
        timer.expired().await;
        assert_eq!(started.elapsed(), Duration::from_millis(160));
        timer.expired().await;
        assert_eq!(started.elapsed(), Duration::from_millis(160));
    }

    #[tokio::test(start_paused = true)]
    async fn a_finished_result_beats_an_expired_limit() {
        assert_eq!(within(Duration::ZERO, async { 7 }).await, Some(7));
    }

    #[test]
    fn formats_milliseconds_in_utc() {
        assert_eq!(iso(SystemTime::UNIX_EPOCH + Duration::from_millis(1_500)), "1970-01-01T00:00:01.500Z");
    }
}
