//! 应答缓存、期限与失效。

use crate::messages::{A, AAAA, PTR, SOA, address, query, record, response, with_opt};
use bytes::Bytes;
use std::{
    cell::{Cell, RefCell},
    future::{Ready, pending, ready},
    hint,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{sync::oneshot, time::advance};
use wataru_base::{Abort, Fault, Result, clock::Tick, resolve::Resolver};
use wataru_dns::{Context, Dns, Question, Transport};

const TIMEOUT: Duration = Duration::from_millis(30);
const RESOLVER: Context<'static> =
    Context { host: "192.0.2.1", port: 53, protocol: Transport::Udp, app: None, component: None };

const NOERROR: u16 = 0x8180;
const TRUNCATED: u16 = 0x8380;
const SERVFAIL: u16 = 0x8182;
const NXDOMAIN: u16 = 0x8183;
const REFUSED: u16 = 0x8185;

fn target(id: u16) -> Bytes {
    query("target.test", A, id)
}

/// 只含一个地址的应答。
fn reply(query: &[u8], last: u8) -> Bytes {
    response(query, NOERROR, &[address(last, 60)], &[])
}

/// 固定策略下的应答服务，并记录交给上游的次数。
struct Lab {
    dns: Dns<()>,
    exchanges: Cell<usize>,
}

impl Lab {
    fn new() -> Self {
        Self { dns: Dns::new(TIMEOUT), exchanges: Cell::new(0) }
    }

    async fn ask_as(
        &self,
        packet: &Bytes,
        context: Context<'_>,
        upstream: impl FnOnce(&Bytes) -> Bytes,
    ) -> Result<Bytes> {
        let exchange = |query: Bytes, _, ()| {
            self.exchanges.set(self.exchanges.get() + 1);
            ready(Ok(upstream(&query)))
        };
        self.dns.answer(packet, &context, &Abort::new(), |_| Ok(()), exchange).await
    }

    async fn ask(&self, packet: &Bytes, upstream: impl FnOnce(&Bytes) -> Bytes) -> Bytes {
        self.ask_as(packet, RESOLVER, upstream).await.unwrap()
    }
}

fn undecided<D>(_: &Question) -> Result<D> {
    panic!("不应判定策略")
}

fn unsent<D>(_: Bytes, _: Abort, _: D) -> Ready<Result<Bytes>> {
    panic!("不应提交给上游")
}

fn changed(result: Result<Bytes>) {
    let fault = result.unwrap_err();
    assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_DNS_CHANGED", Some("DNS")));
    assert_eq!(fault.to_string(), "网络或解析策略已变更");
}

#[tokio::test(start_paused = true)]
async fn a_hit_changes_the_id_and_counts_down_every_ttl_until_the_first_expires() {
    let lab = Lab::new();
    let answers = |first, second| [address(1, first), address(2, second)];
    let ask = async |id| lab.ask(&target(id), |query| response(query, NOERROR, &answers(12, 8), &[])).await;
    assert_eq!(ask(1).await, response(&target(1), NOERROR, &answers(12, 8), &[]));
    advance(Duration::from_millis(7999)).await;
    assert_eq!(ask(2).await, response(&target(2), NOERROR, &answers(5, 1), &[]));
    assert_eq!(lab.exchanges.get(), 1);
    advance(Duration::from_millis(1)).await;
    assert_eq!(ask(3).await, response(&target(3), NOERROR, &answers(12, 8), &[]));
    assert_eq!(lab.exchanges.get(), 2);
    lab.dns.invalidate();
    ask(4).await;
    assert_eq!(lab.exchanges.get(), 3);
}

#[tokio::test(start_paused = true)]
async fn negative_answers_last_as_long_as_the_shorter_soa_value() {
    // MNAME 和 RNAME 使用压缩指针，MINIMUM 为 3。
    let data = [&[0xc0, 12, 0xc0, 12][..], &[0; 16], &[0, 0, 0, 3]].concat();
    for flags in [NXDOMAIN, NOERROR] {
        let lab = Lab::new();
        let ask = async |id| lab.ask(&target(id), |query| response(query, flags, &[], &[record(SOA, &data, 9)])).await;
        ask(1).await;
        advance(Duration::from_secs(2)).await;
        assert_eq!(ask(2).await, response(&target(2), flags, &[], &[record(SOA, &data, 1)]));
        assert_eq!(lab.exchanges.get(), 1);
        advance(Duration::from_secs(1)).await;
        ask(3).await;
        assert_eq!(lab.exchanges.get(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn server_failures_are_kept_for_one_second_only() {
    for flags in [SERVFAIL, REFUSED] {
        let lab = Lab::new();
        let ask = async |id| lab.ask(&target(id), |query| response(query, flags, &[], &[])).await;
        ask(1).await;
        advance(Duration::from_millis(999)).await;
        assert_eq!(ask(2).await, response(&target(2), flags, &[], &[]));
        assert_eq!(lab.exchanges.get(), 1);
        advance(Duration::from_millis(1)).await;
        ask(3).await;
        assert_eq!(lab.exchanges.get(), 2);
    }
}

#[tokio::test]
async fn cancellation_during_a_decision_prevents_a_cache_hit() {
    let lab = Lab::new();
    let packet = target(1);
    lab.ask(&packet, |query| reply(query, 1)).await;
    let signal = Abort::new();
    let decide = |_: &Question| {
        signal.abort(Fault::aborted("应用已断开"));
        Ok(())
    };
    let result = lab.dns.answer(&packet, &RESOLVER, &signal, decide, unsent).await;
    assert_eq!(result, Err(Fault::aborted("应用已断开")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outdated_decision_cannot_reuse_a_new_networks_answer() {
    let lab = Lab::new();
    let packet = target(1);
    let decide = |_: &Question| {
        lab.dns.invalidate();
        // 旧判定尚未返回，新一代已用同一个键填充缓存。
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(lab.ask(&packet, |query| reply(query, 2)));
        });
        Ok(())
    };
    changed(lab.dns.answer(&packet, &RESOLVER, &Abort::new(), decide, unsent).await);
    assert_eq!(lab.ask(&packet, |_| unreachable!()).await, reply(&packet, 2));
}

#[tokio::test]
async fn answers_without_a_reliable_lifetime_are_never_reused() {
    let plain = target(1);
    let edns = with_opt(&plain, 1232, &[]);
    for (packet, upstream) in [
        (&plain, response(&plain, TRUNCATED, &[], &[])),
        (&plain, response(&plain, NXDOMAIN, &[], &[])),
        (&plain, response(&plain, NOERROR, &[], &[])),
        (&plain, response(&plain, NOERROR, &[address(1, 0)], &[])),
        (&plain, response(&plain, NOERROR, &[address(1, 0x8000_0001)], &[])),
        (&edns, with_opt(&reply(&plain, 1), 1232, &[])),
        (&edns, reply(&plain, 1)),
    ] {
        let lab = Lab::new();
        for exchanges in 1..=2 {
            assert_eq!(lab.ask(packet, |_| upstream.clone()).await, upstream);
            assert_eq!(lab.exchanges.get(), exchanges);
        }
    }
}

/// 出口总是经 TCP 查询；请求者用 UDP 放不下时得到截断标志，改用 TCP 重查得到完整记录。
#[tokio::test]
async fn large_answers_are_truncated_for_udp_and_complete_over_tcp() {
    let lab = Lab::new();
    let tcp = Context { protocol: Transport::Tcp, ..RESOLVER };
    let plain = target(1);
    let edns = with_opt(&plain, 1232, &[]);
    let answer = |count| response(&plain, NOERROR, &vec![address(1, 60); count], &[]);
    let truncated = response(&plain, TRUNCATED, &[], &[]);
    let opt = |packet: &Bytes| with_opt(packet, 1232, &[]);

    assert_eq!(lab.ask(&plain, |_| answer(40)).await, truncated);
    assert_eq!(lab.ask_as(&plain, tcp, |_| answer(40)).await.unwrap(), answer(40));
    assert_eq!(lab.ask(&edns, |_| opt(&answer(40))).await, opt(&answer(40)));
    assert_eq!(lab.ask(&edns, |_| opt(&answer(80))).await, opt(&truncated));
    assert_eq!(lab.ask_as(&edns, tcp, |_| opt(&answer(80))).await.unwrap(), opt(&answer(80)));
}

#[tokio::test]
async fn only_the_same_source_question_and_decision_share_an_answer() {
    let packet = target(1);
    let decision = ["proxy", "A", "UU", "1"];
    let mut without_recursion = packet.to_vec();
    without_recursion[2] = 0;
    let cases = [
        (RESOLVER, decision, packet.clone()),
        (Context { app: Some("org.example.app"), ..RESOLVER }, decision, packet.clone()),
        (Context { host: "192.0.2.2", ..RESOLVER }, decision, packet.clone()),
        (Context { port: 5353, ..RESOLVER }, decision, packet.clone()),
        (Context { protocol: Transport::Tcp, ..RESOLVER }, decision, packet.clone()),
        (Context { component: Some(false), ..RESOLVER }, decision, packet.clone()),
        (Context { component: Some(true), ..RESOLVER }, decision, packet.clone()),
        (RESOLVER, ["proxy", "A", "CF", "1"], packet.clone()),
        (RESOLVER, ["proxy", "B", "UU", "1"], packet.clone()),
        (RESOLVER, ["proxy", "A", "UU", "2"], packet.clone()),
        (RESOLVER, ["direct", "A", "UU", "1"], packet.clone()),
        (RESOLVER, decision, query("Target.test", A, 1)),
        (RESOLVER, decision, without_recursion.into()),
    ];
    let dns = Dns::new(TIMEOUT);
    let decided = Cell::new(0);
    for hit in [false, true] {
        for (index, (context, decision, packet)) in cases.iter().enumerate() {
            let decide = |_: &Question| {
                decided.set(decided.get() + 1);
                Ok(*decision)
            };
            let exchange = |query: Bytes, _, given| {
                assert!(!hit && given == *decision);
                ready(Ok(reply(&query, index as u8)))
            };
            let answer = dns.answer(packet, context, &Abort::new(), decide, exchange).await;
            assert_eq!(answer.unwrap(), reply(packet, index as u8));
        }
    }
    assert_eq!(decided.get(), 2 * cases.len());
}

#[tokio::test]
async fn decisions_see_the_lowercase_name_and_the_address_of_complete_reverse_names() {
    let loopback = format!("1.{}ip6.arpa", "0.".repeat(31));
    let cases = [
        ("10.0.0.127.in-addr.arpa", Some("127.0.0.10")),
        (&loopback, Some("::1")),
        ("999.0.0.127.in-addr.arpa", None),
        ("1.0.ip6.arpa", None),
        (".", None),
        ("_HTTP._tcp.Local", None),
    ];
    let dns = Dns::new(TIMEOUT);
    let seen = RefCell::new(Vec::new());
    for (host, _) in cases {
        let decide = |question: &Question| {
            seen.borrow_mut().push(question.clone());
            Ok(())
        };
        let exchange = |query: Bytes, _, ()| ready(Ok(response(&query, NOERROR, &[], &[])));
        dns.answer(&query(host, PTR, 1), &RESOLVER, &Abort::new(), decide, exchange).await.unwrap();
    }
    let expected = cases.map(|(host, ip)| Question { host: host.to_lowercase(), ip: ip.map(str::to_owned) });
    assert_eq!(seen.into_inner(), expected);
}

#[tokio::test]
async fn invalid_queries_are_refused_before_any_decision_or_exchange() {
    let valid = target(1);
    let altered = |at: usize, bytes: &[u8]| {
        let mut packet = valid.to_vec();
        packet[at..at + bytes.len()].copy_from_slice(bytes);
        Bytes::from(packet)
    };
    let dns = Dns::<()>::new(TIMEOUT);
    for packet in [
        Bytes::new(),
        valid.slice(..valid.len() - 1),
        reply(&valid, 1),
        altered(4, &[0, 2]),
        altered(12, &[0xc0, 12]),
        altered(14, b"."),
        query(&"a".repeat(64), A, 1),
        query(&vec!["a".repeat(53); 5].join("."), A, 1),
        [&valid[..], &[0]].concat().into(),
    ] {
        let result = dns.answer(&packet, &RESOLVER, &Abort::new(), undecided, unsent).await;
        assert_eq!(result.unwrap_err().code(), "ERR_DNS_PACKET");
    }
}

#[tokio::test]
async fn invalid_replies_are_refused_and_the_next_query_asks_again() {
    let packet = target(1);
    let valid = reply(&packet, 1);
    let lab = Lab::new();
    let invalid = [
        packet.clone(),
        reply(&query("other.test", A, 1), 1),
        reply(&target(99), 1),
        reply(&query("target.test", AAAA, 1), 1),
        valid.slice(..valid.len() - 1),
        response(&packet, NOERROR, &[record(AAAA, &[0; 4], 60)], &[]),
        response(&packet, NXDOMAIN, &[], &[record(SOA, &[0; 4], 60)]),
    ];
    let count = invalid.len();
    for upstream in invalid {
        let fault = lab.ask_as(&packet, RESOLVER, |_| upstream).await.unwrap_err();
        assert_eq!(fault.code(), "ERR_DNS_PACKET");
    }
    assert_eq!(lab.ask(&packet, |_| valid.clone()).await, valid);
    assert_eq!(lab.exchanges.get(), count + 1);
}

#[tokio::test(start_paused = true)]
async fn invalidation_ends_queries_in_flight() {
    let lab = Lab::new();
    let packet = target(1);
    let (signal, given) = (Abort::new(), RefCell::new(None));
    let (late, held) = oneshot::channel();
    let exchange = |_, signal, ()| {
        given.replace(Some(signal));
        async { Ok(held.await.unwrap()) }
    };
    let stale = lab.dns.answer(&packet, &RESOLVER, &signal, |_| Ok(()), exchange);
    let (stale, ()) = tokio::join!(biased; stale, async { lab.dns.invalidate() });
    changed(stale);
    assert!(given.take().unwrap().is_aborted());
    assert!(!signal.is_aborted());
    // 交换随之释放，迟到的应答无处可去。
    assert!(late.send(reply(&packet, 1)).is_err());
    assert_eq!(lab.ask(&packet, |query| reply(query, 2)).await, reply(&packet, 2));
    assert_eq!(lab.ask(&packet, |_| unreachable!()).await, reply(&packet, 2));
}

/// 应答与失效或调用方离开同时发生时以后者为准，不论应答本身能否复用。
#[tokio::test]
async fn an_answer_completing_during_cancellation_is_neither_returned_nor_kept() {
    let packet = target(1);
    for (ttl, leaving) in [(60, false), (0, false), (60, true), (0, true)] {
        let (lab, signal, left) = (Lab::new(), Abort::new(), Fault::aborted("应用已断开"));
        let cancel = || if leaving { signal.abort(left.clone()) } else { lab.dns.invalidate() };
        let exchange = |query: Bytes, _, ()| async move {
            cancel();
            Ok(response(&query, NOERROR, &[address(1, ttl)], &[]))
        };
        let result = lab.dns.answer(&packet, &RESOLVER, &signal, |_| Ok(()), exchange).await;
        if leaving {
            assert_eq!(result.unwrap_err(), left);
        } else {
            changed(result);
        }
        assert_eq!(lab.ask(&packet, |query| reply(query, 2)).await, reply(&packet, 2));
    }
}

/// 判定失败，或判定期间规则重载使结论作废，都不能继续向上游提交。
#[tokio::test]
async fn failed_or_outdated_decisions_are_not_carried_out() {
    let dns = Dns::<()>::new(TIMEOUT);
    let invalid = Fault::new("ERR_POLICY_TARGET", "无效目标");
    let failed = dns.answer(&target(1), &RESOLVER, &Abort::new(), |_| Err(invalid.clone()), unsent).await;
    assert_eq!(failed.unwrap_err(), invalid);
    let decide = |_: &Question| {
        dns.invalidate();
        Ok(())
    };
    changed(dns.answer(&target(1), &RESOLVER, &Abort::new(), decide, unsent).await);
}

/// 失效与应答在不同线程上竞争。失效返回之后，此前开始的查询不能再影响缓存。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_racing_with_invalidation_never_reach_the_new_cache() {
    let dns = Arc::new(Dns::new(Duration::from_secs(5)));
    let packet = target(1);
    let given = |last| move |query: Bytes, _, ()| ready(Ok(reply(&query, last)));
    for round in 0..200 {
        // 条目越多，清空越久。逐轮改变条数，使应答落在失效过程的不同位置。
        for index in 0..round % 50 {
            let other = query(&format!("n{index}.test"), A, 1);
            dns.answer(&other, &RESOLVER, &Abort::new(), |_| Ok(()), given(1)).await.unwrap();
        }
        let entered = Arc::new(AtomicBool::new(false));
        let stale = tokio::spawn({
            let (dns, packet, entered) = (dns.clone(), packet.clone(), entered.clone());
            async move {
                let exchange = |query: Bytes, _, ()| async move {
                    entered.store(true, Ordering::Relaxed);
                    Ok(reply(&query, 1))
                };
                dns.answer(&packet, &RESOLVER, &Abort::new(), |_| Ok(()), exchange).await
            }
        });
        // 经调度器唤醒要几十微秒，应答早已写完。只有自旋才能让两者真正同时进行。
        while !entered.load(Ordering::Relaxed) && !stale.is_finished() {
            hint::spin_loop();
        }
        dns.invalidate();
        let fresh = dns.answer(&packet, &RESOLVER, &Abort::new(), |_| Ok(()), given(2)).await;
        assert_eq!(fresh.unwrap(), reply(&packet, 2));
        match stale.await.unwrap() {
            Ok(answer) => assert_eq!(answer, reply(&packet, 1)),
            stale => changed(stale),
        }
        let kept = dns.answer(&packet, &RESOLVER, &Abort::new(), |_| Ok(()), unsent).await;
        assert_eq!(kept.unwrap(), reply(&packet, 2));
        dns.invalidate();
    }
}

#[tokio::test(start_paused = true)]
async fn failures_expiry_and_cancellation_are_reported_as_they_are_without_fallback_or_retry() {
    let lookups = Arc::new(AtomicUsize::new(0));
    let resolver = Resolver::with_lookup(Duration::ZERO, {
        let lookups = lookups.clone();
        move |_, _| {
            lookups.fetch_add(1, Ordering::Relaxed);
            Err(Fault::plain("不应使用本机解析"))
        }
    });
    let dns = Dns::with_resolver(TIMEOUT, resolver);
    let packet = target(1);
    let decide = |_: &Question| Ok(());
    let client = Abort::new();

    let offline = Fault::new("ERR_ROUTE_UNAVAILABLE", "offline");
    let failed = dns.answer(&packet, &RESOLVER, &client, decide, |_, _, ()| ready(Err(offline.clone()))).await;
    assert_eq!(failed.unwrap_err(), offline);

    let given = RefCell::new(None);
    let expired = dns.answer(&packet, &RESOLVER, &client, decide, |_, signal, ()| {
        given.replace(Some(signal));
        pending()
    });
    let started = Tick::now();
    let fault = expired.await.unwrap_err();
    assert_eq!(started.elapsed(), TIMEOUT);
    assert_eq!((fault.code(), fault.stage.as_deref()), ("ETIMEDOUT", Some("DNS")));
    assert_eq!(fault.to_string(), "DNS 解析超时");
    assert_eq!(given.take().unwrap().reason(), Some(fault));

    let left = Fault::aborted("应用已断开");
    let waiting = dns.answer(&packet, &RESOLVER, &client, decide, |_, _, ()| pending());
    let (cancelled, ()) = tokio::join!(biased; waiting, async { client.abort(left.clone()) });
    assert_eq!(cancelled.unwrap_err(), left);
    let refused = dns.answer(&packet, &RESOLVER, &client, undecided, unsent).await;
    assert_eq!(refused.unwrap_err(), left);

    let exchange = |query: Bytes, _, ()| ready(Ok(reply(&query, 1)));
    let recovered = dns.answer(&packet, &RESOLVER, &Abort::new(), decide, exchange).await;
    assert_eq!(recovered.unwrap(), reply(&packet, 1));
    assert_eq!(lookups.load(Ordering::Relaxed), 0);
}

/// 相同的并发问题各自执行，后到的应答覆盖先到的，但不改变淘汰次序；到期后重新写入的排到最后。
#[tokio::test(start_paused = true)]
async fn the_entries_written_first_are_evicted_first() {
    let lab = Lab::new();
    let name = |index: usize| query(&format!("n{index}.test"), A, 1);
    let ask = async |index, ttl| {
        lab.ask(&name(index), |query| response(query, NOERROR, &[address(1, ttl)], &[])).await;
        lab.exchanges.get()
    };
    // 失效之前的条目不再占位。
    ask(9999, 60).await;
    lab.dns.invalidate();

    ask(0, 1).await;
    let (release, held) = oneshot::channel();
    let (first, signal) = (name(1), Abort::new());
    let exchange = |query: Bytes, _, ()| async move {
        held.await.unwrap();
        Ok(reply(&query, 2))
    };
    let late = lab.dns.answer(&first, &RESOLVER, &signal, |_| Ok(()), exchange);
    let (late, ()) = tokio::join!(biased; late, async {
        assert_eq!(ask(1, 60).await, 3);
        ask(2, 60).await;
        release.send(()).unwrap();
    });
    assert_eq!(late.unwrap(), reply(&first, 2));
    assert_eq!(lab.ask(&first, |_| unreachable!()).await, reply(&first, 2));

    advance(Duration::from_secs(1)).await;
    for index in 3..1024 {
        ask(index, 60).await;
    }
    // 此时已满。第 0 条到期后重新写入，之后每写一条淘汰一条，依次是第 1、2、3 条。
    let full = ask(0, 60).await;
    ask(1024, 60).await;
    assert_eq!(ask(2, 60).await, full + 1);
    ask(1025, 60).await;
    ask(1026, 60).await;
    for index in (4..1027).chain([0]) {
        assert_eq!(ask(index, 60).await, full + 3, "{index}");
    }
    // 再写 1020 条，把第 4 至 1023 条也淘汰掉，之后才轮到第 0 条。
    for (written, index) in [3, 2, 1].into_iter().chain(2000..3017).enumerate() {
        assert_eq!(ask(index, 60).await, full + 4 + written);
    }
    assert_eq!(ask(0, 60).await, full + 1023);
    ask(3017, 60).await;
    assert_eq!(ask(0, 60).await, full + 1025);
}
