//! 推荐规则发行件的下载。

use crate::{recommended::is_digest, tunnel};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::net::TcpStream;
use url::Url;
use wataru_base::{Abort, Fault, Result, Target, clock::Tick};
use wataru_fetch::{Https, Route};
use wataru_policy::{
    Fetch, Reply,
    source::{ASSETS, Release, fetch_release},
};
use wataru_tls::Trust;

/// 发行信息和发行件经过的全部主机。
const HOSTS: [&str; 4] =
    ["api.github.com", "github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com"];

const MIB: u64 = 1024 * 1024;
/// 一次更新收到的全部正文，包括重试和分块。
const TOTAL_LIMIT: u64 = 128 * MIB;
const MANIFEST_LIMIT: u64 = MIB;
const FILE_LIMIT: u64 = 64 * MIB;

/// 经本机 `port` 上的代理下载比 `current` 新的一版，没有更新的版本时返回 `None`。
pub async fn download(current: &str, port: u16, trust: &Trust, signal: &Abort) -> Result<Option<Release>> {
    let transfer = Transfer { https: Https::via(Proxy(port), trust), received: AtomicU64::new(0) };
    fetch_release(&transfer, Some(current), signal).await
}

/// 只把受信任的发行主机名交给指定入口，不用可能已被接管的本机 DNS。TLS 仍由本进程与发行主机握手，
/// 代理拒绝、断线或证书不符都不会改走直连。
struct Proxy(u16);

impl Route for Proxy {
    const CONNECTION_LIMIT: usize = 8;

    fn check(&self, url: &Url) -> Result<()> {
        let plain = url.port().is_none() && url.username().is_empty() && url.password().is_none();
        let listed = url.host_str().is_some_and(|host| HOSTS.contains(&host));
        if url.scheme() == "https" && plain && listed {
            Ok(())
        } else {
            Err(Fault::plain("规则下载地址不受支持"))
        }
    }

    async fn open(&self, target: &Target, _: &Abort, deadline: Tick) -> Result<TcpStream> {
        match tunnel::connect(self.0, target, deadline).await? {
            tunnel::Open::Connected(stream) => Ok(stream),
            tunnel::Open::Refused => Err(Fault::plain("更新代理建链失败")),
            tunnel::Open::TimedOut => Err(self.timed_out()),
        }
    }

    /// 没有错误码，因此不会重试：代理不应答时，再等几轮也没有结果。
    fn timed_out(&self) -> Fault {
        Fault::plain("等待更新代理超时")
    }
}

/// 一次更新共用的连接和下载预算。
struct Transfer {
    https: Https<Proxy>,
    received: AtomicU64,
}

impl Fetch for Transfer {
    async fn get(&self, url: &str, headers: &[(&str, &str)], signal: &Abort, deadline: Tick) -> Result<Reply> {
        // 只有发行件的请求写明要原始内容。
        let manifest = headers.iter().all(|(name, _)| *name != "Accept");
        let limit = if manifest { MANIFEST_LIMIT } else { FILE_LIMIT };
        let mut size = 0;
        let admit = |part: usize| {
            size += part as u64;
            let total = self.received.fetch_add(part as u64, Ordering::Relaxed) + part as u64;
            if size > limit || total > TOTAL_LIMIT {
                Err(Fault::plain("推荐规则超过下载上限"))
            } else {
                Ok(())
            }
        };
        let reply = self.https.get_admitted(url, headers, signal, deadline, admit).await?;
        if manifest && (200..300).contains(&reply.status) {
            check_manifest(&reply.body)?;
        }
        Ok(reply)
    }
}

/// 所需的每个发行件恰好列出一次，写明摘要，大小在限额之内。
fn check_manifest(body: &[u8]) -> Result<()> {
    let manifest: Value = serde_json::from_slice(body).unwrap_or_default();
    let assets = manifest["assets"].as_array().map_or(&[][..], Vec::as_slice);
    let listed = |name: &&str| {
        let mut entries = assets.iter().filter(|entry| entry["name"] == **name);
        let (Some(entry), None) = (entries.next(), entries.next()) else { return false };
        entry["size"].as_u64().is_some_and(|size| (1..=FILE_LIMIT).contains(&size)) && is_digest(&entry["digest"])
    };
    if ASSETS.iter().all(listed) { Ok(()) } else { Err(Fault::plain("推荐规则发行清单无效")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{CA, Proxy as Entry, Site, Step, Tunnel, expect_reset, path, pending_connect, reply};
    use serde_json::json;
    use std::{sync::Arc, time::Duration};
    use tokio::{sync::Semaphore, task::JoinSet, time::timeout};

    const LATEST: &str = "https://api.github.com/latest";
    const FILE: &str = "https://api.github.com/file";
    const RAW: (&str, &str) = ("Accept", "application/octet-stream");

    /// `received` 是此前已经收到的字节数。
    async fn transfer(received: u64, answer: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static) -> Transfer {
        let site = Site::start(move |request| reply(200, &[], answer(request))).await;
        let entry = Entry::start(move |_| Tunnel::Open(site.port)).await;
        via(&entry, received)
    }

    fn via(entry: &Entry, received: u64) -> Transfer {
        let https = Https::via(Proxy(entry.port), &Trust::from_pem(CA));
        Transfer { https, received: AtomicU64::new(received) }
    }

    async fn fetch(transfer: &Transfer, url: &str, headers: &[(&str, &str)]) -> Result<usize> {
        let deadline = Tick::now() + Duration::from_secs(150);
        transfer.get(url, headers, &Abort::new(), deadline).await.map(|reply| reply.body.len())
    }

    #[tokio::test]
    async fn the_update_deadline_also_limits_the_recommended_proxy() {
        let entry = Entry::start(|_| Tunnel::Reply("HTTP/1.1 502 Bad Gateway\r\n\r\n")).await;
        let transfer = via(&entry, 0);
        let fault = transfer.get(FILE, &[RAW], &Abort::new(), Tick::now()).await.err().unwrap();
        assert!(entry.targets().is_empty());
        assert_eq!(fault.code(), "ETIMEDOUT");
    }

    #[tokio::test]
    async fn cancelling_the_update_resets_an_unanswered_connect() {
        let (port, incoming) = pending_connect("api.github.com:443").await;
        let signal = Abort::new();
        let trust = Trust::from_pem(CA);
        let cancel = async {
            let proxy = incoming.await;
            signal.abort(Fault::aborted("控制台已关闭"));
            proxy
        };
        let (result, proxy) = tokio::join!(download("", port, &trust, &signal), cancel);
        assert_eq!(result.unwrap_err(), Fault::aborted("控制台已关闭"));
        expect_reset(proxy).await;
    }

    #[tokio::test]
    async fn idle_connections_share_the_eight_slots_across_hosts() {
        let pending = Arc::new(Semaphore::new(0));
        let arrived = pending.clone();
        let site = Site::start(move |request| match path(request) {
            "/held" => {
                arrived.add_permits(1);
                Step::Hang
            }
            _ => reply(200, &[], "ok"),
        })
        .await;
        let entry = Entry::limited(8, move |_| Tunnel::Open(site.port)).await;
        let transfer = Arc::new(via(&entry, 0));
        let mut busy = JoinSet::new();
        for _ in 0..7 {
            let transfer = transfer.clone();
            busy.spawn(async move { fetch(&transfer, "https://api.github.com/held", &[RAW]).await });
        }
        let other = "https://release-assets.githubusercontent.com/file";
        timeout(Duration::from_secs(5), async {
            let _waiting = pending.acquire_many(7).await.unwrap();
            // 七条连接一直在用，余下的同站复用，换站时必须释放。
            for url in [FILE, other, other, FILE] {
                assert_eq!(fetch(&transfer, url, &[RAW]).await, Ok(2));
            }
        })
        .await
        .expect("空闲连接不能阻塞其他站点");
        let mut expected = vec!["api.github.com:443"; 8];
        expected.extend(["release-assets.githubusercontent.com:443", "api.github.com:443"]);
        assert_eq!(entry.targets(), expected);
    }

    #[tokio::test]
    async fn all_replies_draw_on_one_budget_and_each_has_its_own_limit() {
        let too_much = Err(Fault::plain("推荐规则超过下载上限"));
        let entry = |name| json!({ "name": name, "size": 1, "digest": format!("sha256:{}", "0".repeat(64)) });
        let mut manifest = json!({ "assets": ASSETS.map(entry) }).to_string();
        manifest += &" ".repeat(MANIFEST_LIMIT as usize - manifest.len());
        let answer = move |request: &str| match path(request) {
            "/latest" => manifest.clone().into_bytes(),
            _ => vec![0; MANIFEST_LIMIT as usize + 1],
        };
        // 剩余的预算恰好够两份清单。
        let transfer = transfer(TOTAL_LIMIT - 2 * MANIFEST_LIMIT, answer).await;
        for _ in 0..2 {
            assert_eq!(fetch(&transfer, LATEST, &[]).await, Ok(MANIFEST_LIMIT as usize));
        }
        assert_eq!(fetch(&transfer, LATEST, &[]).await, too_much);

        // 预算充足时，清单仍不能超过 1 MiB，发行件不受这个限制。
        transfer.received.store(0, Ordering::Relaxed);
        assert_eq!(fetch(&transfer, FILE, &[]).await, too_much);
        assert_eq!(fetch(&transfer, FILE, &[RAW]).await, Ok(MANIFEST_LIMIT as usize + 1));
    }

    #[tokio::test]
    async fn a_file_larger_than_any_listed_size_is_cut_off() {
        let transfer = transfer(0, |_| vec![0; FILE_LIMIT as usize + 1]).await;
        assert_eq!(fetch(&transfer, FILE, &[RAW]).await, Err(Fault::plain("推荐规则超过下载上限")));
    }
}
