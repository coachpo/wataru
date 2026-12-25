//! 规则更新和订阅下载使用的 HTTPS GET。
//!
//! 只信任内置的公共 CA，不读取系统、环境或本应用的代理设置：更新规则不能依赖正在被更新的规则。
//! 默认直接连接，需要经过指定的入口时由调用方给出 [`Route`]。

mod connection;

pub use connection::Connection;

use std::{
    future::Future,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::net::TcpStream;
use twinferry_base::{Abort, Fault, Result, Target, clock::within, dial::Dial, resolve::Resolver};
use twinferry_http1::ResponseHead;
use twinferry_policy::{Fetch, Reply};
use twinferry_tls::{Trust, WebTls};
use url::Url;

/// 从发起请求到收到完整响应头的期限。
const HEAD_LIMIT: Duration = Duration::from_secs(10);
const MAX_HEAD: usize = 64 * 1024;
const MAX_REDIRECTS: usize = 5;

/// 下载经过的线路，以及允许访问的地址。
pub trait Route: Send + Sync {
    /// 在发出每个请求之前核对地址，重定向得到的也不例外。
    fn check(&self, url: &Url) -> Result<()>;
    /// 接通目标，不含 TLS。等待响应头的期限从这里算起。
    fn open(&self, target: &Target, signal: &Abort) -> impl Future<Output = Result<TcpStream>> + Send;
    /// 期限已到仍未接通时的错误。
    fn timed_out(&self) -> Fault;
}

/// 由系统解析，直接连接。
pub struct Direct(Resolver);

impl Route for Direct {
    fn check(&self, _: &Url) -> Result<()> {
        Ok(())
    }

    async fn open(&self, target: &Target, signal: &Abort) -> Result<TcpStream> {
        let dial = Dial { target, timeout: HEAD_LIMIT, resolver: &self.0, avoid: None, signal };
        dial.open(&AtomicBool::new(false)).await
    }

    fn timed_out(&self) -> Fault {
        no_response()
    }
}

/// 分块下载会向同一主机发起几十个请求，空闲连接留作复用。
pub struct Https<R = Direct> {
    web: WebTls,
    route: R,
    idle: Mutex<Vec<(Target, Connection)>>,
}

impl Default for Https {
    fn default() -> Self {
        Self::with_trust(&Trust::bundled())
    }
}

impl Https {
    pub fn with_trust(trust: &Trust) -> Self {
        Self::via(Direct(Resolver::new(Duration::ZERO)), trust)
    }
}

impl<R: Route> Fetch for Https<R> {
    async fn get(&self, url: &str, headers: &[(&str, &str)], signal: &Abort) -> Result<Reply> {
        self.get_admitted(url, headers, signal, |_| Ok(())).await
    }
}

impl<R: Route> Https<R> {
    pub fn via(route: R, trust: &Trust) -> Self {
        Self { web: WebTls::new(trust), route, idle: Mutex::default() }
    }

    /// 同 [`Fetch::get`]。每收到一段正文，先把长度交给 `admit`，它返回错误时放弃下载。
    pub async fn get_admitted(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        signal: &Abort,
        admit: impl FnMut(usize) -> Result<()> + Send,
    ) -> Result<Reply> {
        signal.attempt(Box::pin(self.follow(url, headers, signal, admit))).await
    }

    async fn follow(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        signal: &Abort,
        admit: impl FnMut(usize) -> Result<()> + Send,
    ) -> Result<Reply> {
        let refused = || Fault::plain("规则下载重定向无效");
        let mut url = Url::parse(url).map_err(|_| refused())?;
        for _ in 0..=MAX_REDIRECTS {
            self.route.check(&url)?;
            let opening = AtomicBool::new(false);
            let expired = || if opening.load(Ordering::Relaxed) { self.route.timed_out() } else { no_response() };
            let (head, mut connection, target) = within(HEAD_LIMIT, self.request(&url, headers, signal, &opening))
                .await
                .unwrap_or_else(|| Err(expired()))?;
            let location = head.headers.get("location").filter(|_| matches!(head.status, 301 | 302 | 303 | 307 | 308));
            if let Some(location) = location {
                let next = std::str::from_utf8(location).ok().and_then(|location| url.join(location).ok());
                url = next
                    .filter(|next| next.scheme() == "https" && next.username().is_empty() && next.password().is_none())
                    .ok_or_else(refused)?;
                continue;
            }
            let content_range = head.headers.get("content-range").map(|value| String::from_utf8_lossy(value).into());
            let mut reply = Reply { status: head.status, content_range, final_url: url.into(), body: Vec::new() };
            // 失败的应答只看状态码。它的正文没有用处，也不该等它收完。
            if (200..300).contains(&head.status) {
                reply.body = connection.body(&head, admit).await?;
                if connection.is_reusable(&head) {
                    self.idle.lock().expect("空闲连接锁").push((target, connection));
                }
            }
            return Ok(reply);
        }
        Err(refused())
    }

    /// 发出请求并读到响应头。`opening` 标出当前是否在等待线路接通。
    async fn request(
        &self,
        url: &Url,
        headers: &[(&str, &str)],
        signal: &Abort,
        opening: &AtomicBool,
    ) -> Result<(ResponseHead, Connection, Target)> {
        let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
        let target = Target::new(host, url.port_or_known_default().unwrap_or(443));
        let fields = [&[("User-Agent", "TwinFerry")], headers].concat();
        // 空闲连接可能刚被对端关闭。GET 可以安全重发，换新连接再试一次。
        if let Some(idle) = self.reuse(&target)
            && let Ok((head, connection)) = idle.get(url, &fields, MAX_HEAD).await
        {
            return Ok((head, connection, target));
        }
        opening.store(true, Ordering::Relaxed);
        let stream = self.route.open(&target, signal).await?;
        opening.store(false, Ordering::Relaxed);
        let (head, connection) = Connection::open(&self.web, stream, host).await?.get(url, &fields, MAX_HEAD).await?;
        Ok((head, connection, target))
    }

    fn reuse(&self, target: &Target) -> Option<Connection> {
        let mut idle = self.idle.lock().expect("空闲连接锁");
        let index = idle.iter().position(|(known, _)| known == target)?;
        Some(idle.swap_remove(index).1)
    }
}

fn no_response() -> Fault {
    Fault::timed_out("等待规则响应超时")
}
