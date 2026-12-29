//! 规则更新和订阅下载使用的 HTTPS GET。
//!
//! 只信任内置的公共 CA，不读取系统、环境或本应用的代理设置：更新规则不能依赖正在被更新的规则。
//! 默认直接连接，需要经过指定的入口时由调用方给出 [`Route`]。

mod connection;

pub use connection::Connection;

use std::{future::Future, sync::Mutex, time::Duration};
use tokio::{net::TcpStream, sync::Semaphore};
use url::Url;
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::{Tick, with_deadline, within},
    dial::Dial,
    fault::{RESET, TIMED_OUT},
    resolve::Resolver,
};
use wataru_http1::ResponseHead;
use wataru_policy::{Fetch, Reply};
use wataru_tls::{Trust, WebTls};

/// 在一条连接上从发起请求到收到完整响应头的期限，包括接通新的线路。
const HEAD_LIMIT: Duration = Duration::from_secs(10);
const MAX_HEAD: usize = 64 * 1024;
const MAX_REDIRECTS: usize = 5;

/// 下载经过的线路，以及允许访问的地址。
pub trait Route: Send + Sync {
    /// 一个下载器在所有站点的连接总上限，包括空闲连接。0 表示不限制。
    const CONNECTION_LIMIT: usize = 0;

    /// 在发出每个请求之前核对地址，重定向得到的也不例外。
    fn check(&self, url: &Url) -> Result<()>;
    /// 接通目标，不含 TLS。与等待响应头共用 `deadline`，到期不能再发起连接。
    fn open(&self, target: &Target, signal: &Abort, deadline: Tick) -> impl Future<Output = Result<TcpStream>> + Send;
    /// 期限已到仍未接通时的错误。
    fn timed_out(&self) -> Fault;
}

/// 由系统解析，直接连接。
pub struct Direct(Resolver);

impl Route for Direct {
    fn check(&self, _: &Url) -> Result<()> {
        Ok(())
    }

    async fn open(&self, target: &Target, signal: &Abort, deadline: Tick) -> Result<TcpStream> {
        let dial = Dial { target, timeout: HEAD_LIMIT, resolver: &self.0, avoid: None, signal };
        dial.open(deadline).await?.ok_or_else(|| self.timed_out())
    }

    fn timed_out(&self) -> Fault {
        no_response()
    }
}

/// 分块下载会向同一主机发起几十个请求，空闲连接留作复用。
pub struct Https<R = Direct> {
    web: WebTls,
    route: R,
    slots: Semaphore,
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
    async fn get(&self, url: &str, headers: &[(&str, &str)], signal: &Abort, deadline: Tick) -> Result<Reply> {
        self.get_admitted(url, headers, signal, deadline, |_| Ok(())).await
    }
}

impl<R: Route> Https<R> {
    pub fn via(route: R, trust: &Trust) -> Self {
        let limit = if R::CONNECTION_LIMIT == 0 { Semaphore::MAX_PERMITS } else { R::CONNECTION_LIMIT };
        Self { web: WebTls::new(trust), route, slots: Semaphore::new(limit), idle: Mutex::default() }
    }

    /// 同 [`Fetch::get`]。每收到一段正文，先把长度交给 `admit`，它返回错误时放弃下载。
    pub async fn get_admitted(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        signal: &Abort,
        deadline: Tick,
        admit: impl FnMut(usize) -> Result<()> + Send,
    ) -> Result<Reply> {
        signal.attempt(Box::pin(self.follow(url, headers, signal, deadline, admit))).await
    }

    async fn follow(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        signal: &Abort,
        deadline: Tick,
        admit: impl FnMut(usize) -> Result<()> + Send,
    ) -> Result<Reply> {
        let refused = || Fault::plain("规则下载重定向无效");
        let mut url = Url::parse(url).map_err(|_| refused())?;
        // 排队不计入等待响应头的期限。各跳依次使用同一名额，丢弃请求时一并归还。
        let _slot = self.slots.acquire().await.expect("信号量不会关闭");
        for _ in 0..=MAX_REDIRECTS {
            self.route.check(&url)?;
            let (head, mut connection, target) = self.request(&url, headers, signal, deadline).await?;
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

    /// 发出请求并读到响应头。
    async fn request(
        &self,
        url: &Url,
        headers: &[(&str, &str)],
        signal: &Abort,
        deadline: Tick,
    ) -> Result<(ResponseHead, Connection, Target)> {
        let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
        let target = Target::new(host, url.port_or_known_default().unwrap_or(443));
        let fields = [&[("User-Agent", "Wataru")], headers].concat();
        // 排队和重定向可能耗尽整次更新的期限。空闲连接失效后只重置响应头期限。
        check_deadline(deadline)?;
        if let Some(idle) = self.reuse(&target)
            && let Some(response) = within(HEAD_LIMIT, idle.get(url, &fields, MAX_HEAD)).await
        {
            match response {
                Ok((head, connection)) => return Ok((head, connection, target)),
                // 复用时读写都可能先发现连接已断。TLS 或 HTTP 协议错误不能重试。
                Err(fault) if matches!(fault.code(), RESET | TIMED_OUT | "EPIPE" | "ENOTCONN" | "ECONNABORTED") => {}
                Err(fault) => return Err(fault),
            }
        }
        let mut connected = false;
        let fresh = async |head_deadline: Tick| {
            let deadline = head_deadline.min(deadline);
            check_deadline(deadline)?;
            let stream = self.route.open(&target, signal, deadline).await?;
            connected = true;
            check_deadline(deadline)?;
            let connection = Connection::open(&self.web, stream, host).await?;
            check_deadline(deadline)?;
            connection.get(url, &fields, MAX_HEAD).await
        };
        let response = with_deadline(HEAD_LIMIT, fresh).await;
        let (head, connection) =
            response.ok_or_else(|| if connected { no_response() } else { self.route.timed_out() })??;
        Ok((head, connection, target))
    }

    fn reuse(&self, target: &Target) -> Option<Connection> {
        let mut idle = self.idle.lock().expect("空闲连接锁");
        if let Some(index) = idle.iter().position(|(known, _)| known == target) {
            return Some(idle.swap_remove(index).1);
        }
        // 空闲连接借用未分配的名额，不持有许可。当前请求拿到的名额若已被借用，先断开一条再拨号。
        if idle.len() > self.slots.available_permits() {
            idle.pop();
        }
        None
    }
}

fn no_response() -> Fault {
    Fault::timed_out("等待规则响应超时")
}

fn check_deadline(deadline: Tick) -> Result<()> {
    if Tick::now() >= deadline { Err(no_response()) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::mpsc,
        task::{Context, Waker},
    };

    async fn a_ready_lookup_cannot_start_tcp_after(limit: Duration) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://late.test:{}/", listener.local_addr().unwrap().port());
        let (release, gate) = mpsc::channel();
        let gate = Mutex::new(gate);
        let resolver = Resolver::with_lookup(HEAD_LIMIT, move |_, _| {
            gate.lock().unwrap().recv().unwrap();
            Ok(vec!["127.0.0.1:0".parse().unwrap()])
        });
        let client = Https::via(Direct(resolver.clone()), &Trust::bundled());
        let signal = Abort::new();
        let mut request = Box::pin(client.get(&url, &[], &signal, Tick::now() + limit));
        assert!(request.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        // 等同一次查询完成，但直到期限过去才恢复下载任务。
        release.send(()).unwrap();
        resolver.lookup("late.test", true, &signal, None).await.unwrap();
        tokio::time::pause();
        tokio::time::advance(HEAD_LIMIT.min(limit)).await;
        assert_eq!(request.await.err(), Some(no_response()));
        assert!(within(HEAD_LIMIT, listener.accept()).await.is_none());
    }

    #[tokio::test]
    async fn a_ready_lookup_cannot_start_tcp_after_the_header_deadline() {
        a_ready_lookup_cannot_start_tcp_after(HEAD_LIMIT * 2).await;
    }

    #[tokio::test]
    async fn a_ready_lookup_cannot_start_tcp_after_the_update_deadline() {
        a_ready_lookup_cannot_start_tcp_after(HEAD_LIMIT / 2).await;
    }
}
