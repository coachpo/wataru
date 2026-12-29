//! 直连目标的系统解析。

use std::{
    net::SocketAddr,
    sync::{Mutex, mpsc},
    time::Duration,
};
use tokio::net::TcpListener;
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::Tick,
    dial::Dial,
    resolve::{Addresses, Lookup, Resolver, UdpLookup, system_lookup},
};
use wataru_dns::Dns;

const LIMIT: Duration = Duration::from_secs(5);

/// 由测试逐个放行的系统解析。
fn held(timeout: Duration) -> (Dns<()>, mpsc::Sender<Result<Addresses>>) {
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    let resolver = Resolver::with_lookup(Duration::ZERO, move |_, _| {
        gate.lock().unwrap().recv().unwrap_or_else(|_| Err(Fault::plain("测试已结束")))
    });
    (Dns::with_resolver(timeout, resolver), release)
}

/// 默认的实例直接询问系统，hosts 中的名称也能解析。
#[tokio::test]
async fn names_are_resolved_by_the_system_by_default() {
    let (dns, signal) = (Dns::<()>::new(LIMIT), Abort::new());
    let found = dns.resolve("localhost", &signal, Tick::now() + LIMIT).await.unwrap();
    assert!(found.iter().all(|address| address.ip().is_loopback()));
    let udp = dns.resolve_udp("localhost", &signal, Tick::now() + LIMIT).await.unwrap();
    assert!(udp.iter().any(|address| address.is_ipv6() && address.ip().is_loopback()));
}

#[tokio::test]
async fn system_results_keep_every_address_in_order() {
    let (dns, release) = held(LIMIT);
    let both: Addresses = ["[::1]:0", "127.0.0.1:0"].map(|address| address.parse::<SocketAddr>().unwrap()).into();
    release.send(Ok(both.clone())).unwrap();
    assert_eq!(dns.resolve("lan.test", &Abort::new(), Tick::now() + LIMIT).await, Ok(both));
}

/// 阶段决定自动模式能否改走代理：名称解析失败不是建链失败。
#[tokio::test]
async fn failures_are_always_attributed_to_resolution() {
    let (dns, release) = held(LIMIT);
    let (target, signal) = (Target::new("lan.test", 80), Abort::new());
    let dial = Dial { target: &target, timeout: LIMIT, resolver: &dns, avoid: None, signal: &signal };
    let missing = Fault::new("ENOTFOUND", "getaddrinfo ENOTFOUND lan.test");
    for fault in [missing.clone(), missing.clone().with_stage("TCP/TLS")] {
        release.send(Err(fault)).unwrap();
        assert_eq!(dial.connect().await.unwrap_err(), missing.clone().with_stage("DNS"));
    }
}

#[tokio::test(start_paused = true)]
async fn waiting_ends_at_the_limit_on_invalidation_or_when_the_caller_leaves() {
    let (dns, _release) = held(Duration::from_millis(30));
    let (signal, started) = (Abort::new(), Tick::now());
    let fault = dns.resolve("lan.test", &signal, Tick::now() + LIMIT).await.unwrap_err();
    assert_eq!(started.elapsed(), Duration::from_millis(30));
    assert_eq!((fault.code(), fault.stage.as_deref()), ("ETIMEDOUT", Some("DNS")));
    assert_eq!(fault.to_string(), "DNS 解析超时");

    let (stale, udp, ()) = tokio::join!(biased;
        dns.resolve("lan.test", &signal, Tick::now() + LIMIT),
        dns.resolve_udp("lan.test", &signal, Tick::now() + LIMIT),
        async { dns.invalidate() },
    );
    assert_eq!(udp, stale);
    let fault = stale.unwrap_err();
    assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_DNS_CHANGED", Some("DNS")));

    let left = Fault::aborted("应用已断开");
    let leave = async { signal.abort(left.clone()) };
    let (cancelled, ()) = tokio::join!(biased; dns.resolve("lan.test", &signal, Tick::now() + LIMIT), leave);
    assert_eq!(cancelled, Err(left.clone()));
    assert_eq!(dns.resolve("lan.test", &signal, Tick::now() + LIMIT).await, Err(left));
}

#[tokio::test]
async fn a_later_caller_cancellation_does_not_replace_invalidation() {
    let (dns, _release) = held(LIMIT);
    let signal = Abort::new();
    let (result, ()) = tokio::join!(biased; dns.resolve("lan.test", &signal, Tick::now() + LIMIT), async {
        dns.invalidate();
        signal.abort(Fault::aborted("应用已断开"));
    });
    assert_eq!(result.unwrap_err().code(), "ERR_DNS_CHANGED");
}

#[tokio::test]
async fn localhost_is_reachable_in_both_families() {
    for host in ["127.0.0.1", "::1"] {
        let listener = TcpListener::bind((host, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        // 逐个地址族取系统结果，不按本机配置筛选：隔离容器可能只有回环上的 IPv6。
        let resolver = Resolver::with_lookup(Duration::ZERO, move |host, _| {
            let found = system_lookup(host, false)?;
            Ok(found.into_iter().filter(|found| found.is_ipv4() == address.is_ipv4()).collect())
        });
        let dns = Dns::<()>::with_resolver(LIMIT, resolver);
        let (target, signal) = (Target::new("localhost", address.port()), Abort::new());
        let dial = Dial { target: &target, timeout: LIMIT, resolver: &dns, avoid: None, signal: &signal };
        let stream = dial.connect().await.unwrap();
        assert_eq!(stream.peer_addr().unwrap(), address);
        assert_eq!(listener.accept().await.unwrap().1, stream.local_addr().unwrap());
    }
}
