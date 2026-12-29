//! 依次在候选线路上建链。
//!
//! 只在目标还没有被访问时换线：提交目标之前的线路故障，或出口因缺少能力而拒绝。此后的失败直接返回，
//! 同一个请求不能经不同线路让目标收到两次。建链成功后不再经过这里，已交接的业务数据不会被重发。

use crate::{
    Path, Watch,
    faults::{is_link_failure, outdated, superseded},
    selection::{Attempt, Selection},
};
use std::{
    convert::Infallible,
    future::pending,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    time::Duration,
};
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::{Tick, sleep, within},
};
use wataru_config::RouteKind;
use wataru_tunnel::{
    Tunnel, link,
    open::{Exit, Observer, open_packet_with_pending, open_tcp_until, stage},
    packet::{Capabilities, Grant, Request},
    proto::CAPABILITY,
};

const UU: &str = "UU";

/// 在一条线路上完成一次建链，不重试也不换线。返回的连接丢弃时视为取消。
pub(crate) trait Open: Sync {
    type Link: Send;

    fn open(
        &self,
        exit: &Exit,
        signal: &Abort,
        deadline: Tick,
        observer: Observer<'_>,
    ) -> impl Future<Output = Result<Self::Link>> + Send;

    /// 出口具备这些能力时能否满足本次要求。
    fn supported_by(&self, _: Capabilities) -> bool {
        true
    }

    /// 数据报会话要在交接时一并登记，以便切网时按新锁定策略撤销。
    fn session(_: &Self::Link) -> Option<(Capabilities, link::Observer)> {
        None
    }
}

/// 到一个目标的 TCP 隧道。
pub(crate) struct Stream<'a>(pub &'a Target);

impl Open for Stream<'_> {
    type Link = Tunnel;

    async fn open(&self, exit: &Exit, signal: &Abort, deadline: Tick, observer: Observer<'_>) -> Result<Tunnel> {
        open_tcp_until(exit, self.0, signal, deadline, observer).await
    }
}

/// UDP 或 IP 会话。
pub(crate) struct Session<'a> {
    pub request: &'a Request,
    pub lifetime: &'a Abort,
}

impl Open for Session<'_> {
    type Link = (Tunnel, Grant);

    async fn open(
        &self,
        exit: &Exit,
        signal: &Abort,
        deadline: Tick,
        observer: Observer<'_>,
    ) -> Result<(Tunnel, Grant)> {
        open_packet_with_pending(exit, self.request, signal, self.lifetime, deadline, observer).await
    }

    fn supported_by(&self, known: Capabilities) -> bool {
        match self.request {
            Request::Probe => true,
            Request::Udp(_) => known.udp,
            Request::Ip { .. } => known.ip,
        }
    }

    fn session((tunnel, grant): &(Tunnel, Grant)) -> Option<(Capabilities, link::Observer)> {
        Some((grant.capabilities, tunnel.observer()))
    }
}

/// 一次建链的要求。
pub(crate) struct Wanted<'a> {
    /// 规则判定的去向。其中的出口和线路是必须满足的约束，其余字段随每次尝试一起报告。
    pub path: Path,
    pub signal: &'a Abort,
    /// 各候选、拨号、认证和 OPEN 共用的总期限。
    pub deadline: Tick,
    /// 成功后成为当前线路。检查和 DNS 查询不改变业务正在使用的线路。
    pub adopt: bool,
    pub watch: &'a dyn Watch,
}

/// 到期后仍可交接已经完成的结果，但不能启动新工作。
pub(crate) fn check_deadline(deadline: Tick) -> Result<()> {
    if Tick::now() >= deadline {
        return Err(Fault::timed_out("建链超时"));
    }
    Ok(())
}

/// 正在建链的业务。持有期间它的出口不开始新的探测。
struct Opening<'a> {
    selection: &'a Selection,
    endpoint: usize,
}

impl<'a> Opening<'a> {
    fn new(selection: &'a Selection, endpoint: usize) -> Self {
        selection.lock().opening[endpoint] += 1;
        Self { selection, endpoint }
    }

    /// 出口可能只接受一条连接，正在进行的探测先占着它。等探测结束，最多等 `share`，到时取消探测。
    /// 返回是否等待过。
    async fn outlast_probe(&self, share: Duration) -> bool {
        let Self { selection, endpoint } = *self;
        let Some(probe) = selection.probing(&selection.lock(), endpoint) else { return false };
        let finished = selection.until(|state| selection.probing(state, endpoint).is_none().then_some(()));
        if within(share, finished).await.is_none() {
            probe.abort(Fault::aborted("探测已让位给业务"));
        }
        true
    }
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        self.selection.lock().opening[self.endpoint] -= 1;
    }
}

impl Selection {
    /// 返回首个建成的连接和它所在的线路。调用方取消或切网时返回取消的原因；快照在提交目标之前被取代时
    /// 返回 `ERR_SUPERSEDED`，此时目标没有被访问过，可以在新快照上重新判定。
    pub async fn connect<O: Open>(&self, wanted: Wanted<'_>, target: &O) -> Result<(O::Link, usize)> {
        let signal = self.pending(wanted.signal);
        let work = async {
            let preparing = async {
                check_deadline(wanted.deadline)?;
                let mut lines = self.candidates(&wanted, target).await?;
                check_deadline(wanted.deadline)?;
                let opening = Opening::new(self, self.lines[lines[0]].endpoint);
                // 探测和每条候选各占一份时间，一条迟迟没有应答的线路不能耗尽全部备选的期限。
                if opening.outlast_probe(budget(wanted.deadline, lines.len() + 1)).await {
                    // 探测结果可能改变次序，等待期间线路也可能已经变化。
                    lines = self.candidates(&wanted, target).await?;
                }
                Ok((lines, opening))
            };
            let (lines, _opening) = self.retired.attempt(preparing).await?;
            self.try_each(&lines, &wanted, &signal, target).await
        };
        // 取消往往同时引起别的失败，以取消的原因为准。
        signal.attempt(work).await.map_err(|fault| signal.reason().unwrap_or(fault))
    }

    /// 等到有线路可用，按先后返回。正在连接的线路不会挡住已经可用的线路。
    async fn candidates<O: Open>(&self, wanted: &Wanted<'_>, target: &O) -> Result<Vec<usize>> {
        let lines = self.eligible(&wanted.path)?;
        let (ready, only) = {
            let state = self.lock();
            let ready = lines.iter().any(|&line| state.lines[line].is_online());
            let only = if let [line] = lines[..] { Some(self.path(&state, line, &wanted.path)) } else { None };
            (ready, only)
        };
        if let Some(path) = only {
            // 没有选择余地时先报告去向，等待失败也能归到这条线路。
            wanted.watch.path(path);
        }
        if !ready && lines.iter().all(|&line| self.lines[line].kind == RouteKind::Uu) {
            wanted.watch.stage(UU);
        }
        self.until(|state| self.choose(state, &lines, |known| target.supported_by(known))).await
    }

    async fn try_each<O: Open>(
        &self,
        lines: &[usize],
        wanted: &Wanted<'_>,
        signal: &Abort,
        target: &O,
    ) -> Result<(O::Link, usize)> {
        let mut last = None;
        for (tried, &line) in lines.iter().enumerate() {
            signal.check()?;
            self.retired.check()?;
            check_deadline(wanted.deadline)?;
            let (attempt, path) = self.begin(line, &wanted.path);
            wanted.watch.path(path);
            signal.check()?;
            check_deadline(wanted.deadline)?;
            // 给后面的线路各留一份时间。最后一条可以用完剩余时间，由总期限约束。
            let left = lines.len() - tried;
            let slice = (left > 1).then(|| budget(wanted.deadline, left));
            match self.attempt(attempt, slice, wanted, signal, target).await {
                Ok((link, port)) => {
                    self.accept(attempt, signal, wanted.adopt, O::session(&link))?;
                    self.confirm(line, port);
                    return Ok((link, line));
                }
                Err(fault) => {
                    signal.check()?;
                    self.reject(attempt, &fault);
                    // 只有数据报会话会因缺少能力被拒绝，另一条线路可能通往启用了它的出口。
                    if !is_link_failure(&fault) && !fault.is(CAPABILITY) {
                        return Err(fault);
                    }
                    last = Some(fault);
                }
            }
        }
        Err(last.expect("至少有一条候选线路"))
    }

    /// 在一条线路上建链，返回连接和拨号端口。`slice` 只约束提交目标之前的部分：目标拨号仍可用满总期限。
    async fn attempt<O: Open>(
        &self,
        attempt: Attempt,
        slice: Option<Duration>,
        wanted: &Wanted<'_>,
        signal: &Abort,
        target: &O,
    ) -> Result<(O::Link, u16)> {
        // 报告路径后线路可能已经变化，新一代的拨号端点或配置错误都不属于这次尝试。
        let exit = self.exit(attempt.line);
        if !self.is_current(attempt) {
            return Err(outdated());
        }
        let exit = exit?;
        let own = signal.child();
        let submitted = AtomicBool::new(false);
        let observer = |stage| {
            if stage == stage::OPEN {
                submitted.store(true, Relaxed);
                // 结果注定作废，或者应当改走新的路径，都不必再惊动目标。
                if self.retired.is_aborted() {
                    own.abort(superseded());
                } else if !self.is_current(attempt) {
                    own.abort(outdated());
                }
            }
            wanted.watch.stage(stage);
        };
        let expiry = async {
            match slice {
                Some(slice) => sleep(slice).await,
                None => pending().await,
            }
            if !submitted.load(Relaxed) {
                own.abort(Fault::timed_out("线路建链超时"));
            }
            pending::<Infallible>().await
        };
        let retirement = async {
            let reason = self.retired.aborted().await;
            // 已经提交目标的留在原路径上完成，不能让目标收到两次。
            if !submitted.load(Relaxed) {
                own.abort(reason);
            }
            pending::<Infallible>().await
        };
        let link = tokio::select! {
            biased;
            link = target.open(&exit, &own, wanted.deadline, &observer) => link?,
            never = expiry => match never {},
            never = retirement => match never {},
        };
        Ok((link, exit.server.port))
    }
}

/// 剩余时间均分为 `shares` 份后的一份。
fn budget(deadline: Tick, shares: usize) -> Duration {
    let left = deadline.saturating_since(Tick::now());
    (left / u32::try_from(shares).expect("线路数量有限")).max(Duration::from_millis(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Recorder, selection, status, wanted};
    use serde_json::json;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    const SECOND: Duration = Duration::from_secs(1);

    /// 假线路按端口依次执行的步骤。
    #[derive(Clone)]
    enum Step {
        /// 认证通过，提交目标。
        Submit,
        Wait(Duration),
        /// 对端不再应答。
        Hang,
        Fail(Fault),
        /// 恰好在这一刻发生的事。
        Then(Arc<dyn Fn() + Send + Sync>),
    }

    fn then(work: impl Fn() + Send + Sync + 'static) -> Step {
        Step::Then(Arc::new(work))
    }

    fn fail(code: &'static str, stage: &'static str) -> Step {
        Step::Fail(Fault::new(code, "x").at(stage))
    }

    /// 端口为 `1 + 线路序号` 的假线路，记录每次建链和被丢弃的连接。
    #[derive(Default)]
    struct Fake {
        scripts: Vec<Vec<Step>>,
        calls: Mutex<Vec<u16>>,
        discarded: Arc<AtomicUsize>,
        requires_udp: bool,
    }

    struct Link(Arc<AtomicUsize>);

    impl Drop for Link {
        fn drop(&mut self) {
            self.0.fetch_add(1, SeqCst);
        }
    }

    impl Fake {
        fn new(scripts: impl Into<Vec<Vec<Step>>>) -> Self {
            Self { scripts: scripts.into(), ..Self::default() }
        }

        fn calls(&self) -> Vec<u16> {
            std::mem::take(&mut self.calls.lock().unwrap())
        }

        fn discarded(&self) -> usize {
            self.discarded.swap(0, SeqCst)
        }
    }

    impl Open for Fake {
        type Link = Link;

        async fn open(&self, exit: &Exit, signal: &Abort, _: Tick, observer: Observer<'_>) -> Result<Link> {
            let port = exit.server.port;
            self.calls.lock().unwrap().push(port);
            let link = Link(self.discarded.clone());
            let work = async {
                for step in &self.scripts[usize::from(port) - 1] {
                    match step {
                        Step::Submit => {
                            observer(stage::OPEN);
                            signal.check()?;
                        }
                        Step::Wait(delay) => sleep(*delay).await,
                        Step::Hang => pending().await,
                        Step::Fail(fault) => return Err(fault.clone()),
                        Step::Then(work) => work(),
                    }
                }
                Ok(link)
            };
            signal.attempt(work).await
        }

        fn supported_by(&self, known: Capabilities) -> bool {
            known.udp || !self.requires_udp
        }
    }

    /// 两条线路，1 是所选的 UU，2 是 Cloudflare，都已就绪。
    fn pair() -> Arc<Selection> {
        Arc::new(selection(json!([["uu", "uu"], ["cloudflare", "cloudflare"]]), json!({})))
    }

    async fn connect(selection: &Selection, target: &Fake) -> Result<usize> {
        let watch = Recorder::default();
        let signal = Abort::new();
        let link = selection.connect(wanted(&signal, 15 * SECOND, &watch), target).await;
        link.map(|(link, line)| {
            // 已交接的连接不计入被丢弃的。
            std::mem::forget(link);
            line
        })
    }

    #[tokio::test(start_paused = true)]
    async fn measurements_failures_and_networks_decide_the_line() {
        let selection = pair();
        let measure = |line: usize, ms| {
            let known = Capabilities { udp: true, ip: false };
            selection.lock().lines[line].verified(Duration::from_millis(ms), known);
        };
        let healthy = Fake::new([vec![Step::Submit], vec![Step::Submit]]);
        measure(0, 100);
        measure(1, 40);
        assert_eq!(connect(&selection, &healthy).await, Ok(1));
        // 一次跳变还在波动范围内，不来回切换。
        measure(1, 300);
        assert_eq!(connect(&selection, &healthy).await, Ok(1));
        let broken = Fake::new([vec![Step::Submit], vec![fail("ECONNRESET", stage::CONNECT)]]);
        assert_eq!(connect(&selection, &broken).await, Ok(0));
        assert_eq!(broken.calls(), [2, 1]);
        // 失败的线路排到最后，直到探测确认恢复。
        assert_eq!(connect(&selection, &broken).await, Ok(0));
        assert_eq!(broken.calls(), [1]);
        for _ in 0..10 {
            measure(1, 20);
        }
        assert_eq!(connect(&selection, &healthy).await, Ok(1));
        selection.change_network(Some("wired/b".into()));
        assert_eq!(connect(&selection, &healthy).await, Ok(0));
    }

    /// 切网后按新网络的策略重新选择，原来的候选一条也不能继续使用。
    #[tokio::test(start_paused = true)]
    async fn a_network_change_ends_every_unfinished_attempt() {
        for moment in ["waiting", "opening", "finished"] {
            let lines = json!([["uu", "uu"], ["cloudflare", "cloudflare"]]);
            let options = json!({"routePolicies": {"metered": "locked"}, "networkID": "wifi/a"});
            let selection = Arc::new(selection(lines, options));
            let change = {
                let selection = selection.clone();
                move || {
                    selection.change_network(Some("metered/b".into()));
                    selection.update(vec![status("uu", "uu", json!({"state": "failed"}))]);
                }
            };
            let script = match moment {
                "waiting" => vec![],
                "opening" => vec![then(change.clone()), Step::Hang],
                // 目标已经接通，只差交接。
                _ => vec![Step::Submit, then(change.clone())],
            };
            if moment == "waiting" {
                let starting = |id| status(id, id, json!({"state": "starting"}));
                selection.update(vec![starting("uu"), starting("cloudflare")]);
            }
            let target = Fake::new([script, vec![Step::Submit]]);
            let (result, ()) = tokio::join!(biased; connect(&selection, &target), async {
                if moment == "waiting" {
                    change();
                }
            });
            let fault = result.unwrap_err();
            assert_eq!(fault.code(), "ERR_NETWORK_CHANGED", "{moment}");
            assert_eq!(fault.to_string(), "网络环境已变更，请新建连接");
            let calls: &[u16] = if moment == "waiting" { &[] } else { &[1] };
            assert_eq!(target.calls(), calls, "{moment}");
            assert_eq!(target.discarded(), calls.len(), "{moment}");
            let sample = selection.sample();
            assert_eq!((&sample["routePolicy"], sample.get("activeRouteID")), (&json!("locked"), None));
            // 锁定的线路离线，备用线路虽然可用也不能使用。
            assert_eq!(connect(&selection, &target).await.unwrap_err().code(), "ERR_ROUTE_UNAVAILABLE");
            assert!(target.calls().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slices_end_when_the_target_is_submitted() {
        let lines = json!([["a", "tcp"], ["b", "tcp"], ["c", "tcp"]]);
        // 15 秒的期限：第一条占三分之一，第二条占剩余的一半，认证之后不再受自己那一份约束。
        let slow_target = vec![Step::Wait(4 * SECOND), Step::Submit, Step::Wait(6 * SECOND)];
        for (scripts, calls, line, seconds) in [
            ([vec![Step::Hang], vec![Step::Hang], slow_target.clone()], vec![1, 2, 3], 2, 20),
            ([vec![Step::Hang], slow_target.clone(), vec![]], vec![1, 2], 1, 15),
            ([slow_target, vec![], vec![]], vec![1], 0, 10),
            ([vec![fail("ECONNREFUSED", stage::CONNECT)], vec![Step::Hang], vec![]], vec![1, 2, 3], 2, 7),
        ] {
            let selection = selection(lines.clone(), json!({}));
            let target = Fake::new(scripts);
            let started = Tick::now();
            assert_eq!(connect(&selection, &target).await, Ok(line));
            assert_eq!(target.calls(), calls);
            assert_eq!(started.elapsed().as_secs(), seconds);
            let sample = selection.sample();
            if line > 0 {
                let first = &sample["routes"][0];
                assert_eq!((&first["healthy"], &first["stage"]), (&json!(false), &json!("TCP/TLS")));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_request_never_starts_its_first_candidate() {
        let selection = pair();
        let (watch, signal) = (Recorder::default(), Abort::new());
        let target = Fake::new([vec![Step::Submit], vec![Step::Submit]]);
        let expired = wanted(&signal, Duration::ZERO, &watch);
        let fault = selection.connect(expired, &target).await.err().unwrap();
        assert_eq!(fault.code(), "ETIMEDOUT");
        assert!(target.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_prevents_new_attempts_but_not_a_finished_result() {
        let selection = pair();
        let (watch, signal) = (Recorder::default(), Abort::new());
        for retry in [true, false] {
            let mut script = vec![Step::Submit, Step::Wait(SECOND)];
            if retry {
                script.push(fail(CAPABILITY, stage::OPEN));
            }
            let target = Fake::new([script, vec![Step::Submit]]);
            let request = wanted(&signal, SECOND, &watch);
            let result = within(SECOND, selection.connect(request, &target)).await.unwrap();
            assert_eq!(target.calls(), [1]);
            if retry {
                assert_eq!(result.err().unwrap().code(), "ETIMEDOUT");
            } else {
                assert_eq!(result.unwrap().1, 0);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn becoming_ready_at_expiry_does_not_start_a_connection() {
        let selection = pair();
        let starting = |id| status(id, id, json!({"state": "starting"}));
        selection.update(vec![starting("uu"), starting("cloudflare")]);
        let target = Fake::new([vec![Step::Submit], vec![Step::Submit]]);
        let (watch, signal) = (Recorder::default(), Abort::new());
        let opening = selection.connect(wanted(&signal, SECOND, &watch), &target);
        let (result, ()) = tokio::join!(biased; opening, async {
            sleep(SECOND).await;
            selection.update(vec![status("uu", "uu", json!({}))]);
        });
        assert!(target.calls().is_empty());
        assert_eq!(result.err().unwrap().code(), "ETIMEDOUT");
    }

    #[tokio::test(start_paused = true)]
    async fn only_line_failures_before_the_target_try_another_line() {
        let submitted = |step| vec![Step::Submit, step];
        for (script, moves) in [
            (vec![fail("ECONNRESET", stage::CONNECT)], true),
            (vec![fail("ETIMEDOUT", stage::AUTH)], true),
            (submitted(fail("ERR_TUNNEL_CAPABILITY", stage::OPEN)), true),
            (vec![fail("CERT_HAS_EXPIRED", stage::CONNECT)], false),
            (vec![fail("ERR_TUNNEL_AUTH", stage::AUTH)], false),
            (submitted(fail("ERR_TARGET", stage::OPEN)), false),
            // 目标可能已经收到连接，即使是线路中断也不能再走另一条。
            (submitted(fail("ECONNRESET", stage::OPEN)), false),
            (submitted(fail("ETIMEDOUT", stage::OPEN)), false),
            (submitted(fail("ERR_TARGET_DNS", stage::DNS)), false),
        ] {
            let selection = pair();
            let target = Fake::new([script, vec![Step::Submit]]);
            let result = connect(&selection, &target).await;
            assert_eq!(result.is_ok(), moves, "{result:?}");
            assert_eq!(target.calls(), if moves { vec![1, 2] } else { vec![1] });
        }
        // 都不通时返回最后一条的原因。
        let target = Fake::new([vec![fail("ECONNREFUSED", stage::CONNECT)], vec![fail("ECONNRESET", stage::CONNECT)]]);
        assert_eq!(connect(&pair(), &target).await.unwrap_err().code(), "ECONNRESET");
    }

    /// 建链期间线路重启过。目标还没有收到请求时改用下一条；已经提交就只能失败，不能让目标收到两次。
    #[tokio::test(start_paused = true)]
    async fn a_changed_line_is_never_handed_over() {
        for submitted in [false, true] {
            let selection = pair();
            let restart = {
                let selection = selection.clone();
                then(move || selection.update(vec![status("uu", "uu", json!({"componentGeneration": 9}))]))
            };
            let script = if submitted { vec![Step::Submit, restart] } else { vec![restart, Step::Submit] };
            let target = Fake::new([script, vec![Step::Submit]]);
            let result = connect(&selection, &target).await;
            assert_eq!(target.discarded(), 1);
            if submitted {
                let fault = result.unwrap_err();
                assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_ROUTE_UNAVAILABLE", Some("TRANSPORT")));
                assert_eq!(fault.to_string(), "线路在交接前已变更");
                assert_eq!(target.calls(), [1]);
                assert!(!selection.sample().contains_key("activeRouteID"));
            } else {
                assert_eq!((result, target.calls()), (Ok(1), vec![1, 2]));
            }
            // 旧代次的结果不写回。
            assert!(selection.sample()["routes"][0].get("healthy").is_none());
        }
    }

    /// 正在进行的探测只占一份时间，之后让位；让位不算线路故障。按时结束的探测会改变随后的次序。
    #[tokio::test(start_paused = true)]
    async fn business_waits_for_a_probe_only_for_its_share() {
        for (finishes, seconds, line) in [(true, 2, 1), (false, 5, 0)] {
            let selection = pair();
            let probe = Abort::new();
            selection.lock().lines[0].probe = Some(probe.clone());
            let probing = async {
                if finishes {
                    sleep(2 * SECOND).await;
                    assert_eq!(selection.lock().opening, [1]);
                    let fault = Fault::new("ECONNREFUSED", "x").at(stage::CONNECT);
                    selection.lock().lines[0].failed(2 * SECOND, &fault);
                } else {
                    assert_eq!(probe.aborted().await.code(), "ABORT_ERR");
                }
                selection.lock().lines[0].probe = None;
                selection.wake();
            };
            let started = Tick::now();
            let target = Fake::new([vec![Step::Submit], vec![Step::Submit]]);
            let (result, ()) = tokio::join!(connect(&selection, &target), probing);
            assert_eq!((result, started.elapsed().as_secs()), (Ok(line), seconds));
            assert_eq!(probe.is_aborted(), !finishes);
            assert_eq!(selection.lock().opening, [0]);
            assert_eq!(selection.sample()["routes"][0]["healthy"], !finishes);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_connecting_line_is_awaited_only_without_alternatives() {
        let connecting = |id| status(id, "uu", json!({"session": "connecting"}));
        let both_uu = || selection(json!([["a", "uu"], ["b", "uu"]]), json!({}));
        let submit = || Fake::new([vec![Step::Submit], vec![Step::Submit]]);

        let ready = pair();
        ready.update(vec![connecting("uu")]);
        assert_eq!(connect(&ready, &submit()).await, Ok(1));

        // 状态在开始等待之前变化也不会错过。
        let waiting = both_uu();
        waiting.update(vec![connecting("a"), connecting("b")]);
        let (watch, signal, target) = (Recorder::default(), Abort::new(), submit());
        let (result, ()) = tokio::join!(
            biased;
            waiting.connect(wanted(&signal, 15 * SECOND, &watch), &target),
            async { waiting.update(vec![status("b", "uu", json!({}))]) }
        );
        assert_eq!(result.map(|(_, line)| line), Ok(1));
        assert_eq!(watch.stages(), ["UU", "OPEN/RESULT"]);
        // 已有一条就绪，不再报告等待。
        waiting.connect(wanted(&signal, 15 * SECOND, &watch), &target).await.unwrap();
        assert_eq!(watch.stages(), ["UU", "OPEN/RESULT", "OPEN/RESULT"]);

        // 没有一条会自行恢复时立即返回组件给出的原因。
        let lost = both_uu();
        lost.update(vec![connecting("a"), connecting("b")]);
        let fail = |id, code: Option<&str>| status(id, "uu", json!({"state": "backoff", "code": code}));
        let (result, ()) = tokio::join!(biased; connect(&lost, &target), async {
            lost.update(vec![fail("a", None)]);
            tokio::task::yield_now().await;
            lost.update(vec![fail("b", Some("ERR_UU_HELPER"))]);
        });
        let fault = result.unwrap_err();
        assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_UU_HELPER", Some("TRANSPORT")));
        assert_eq!(fault.to_string(), "没有可用线路");
    }

    /// 等待失败也要归到唯一的候选线路。
    #[tokio::test(start_paused = true)]
    async fn the_attempted_line_is_always_reported() {
        let selection = pair();
        let (watch, signal) = (Recorder::default(), Abort::new());
        let target = Fake::new([vec![fail("ECONNREFUSED", stage::CONNECT)], vec![Step::Submit]]);
        selection.connect(wanted(&signal, SECOND, &watch), &target).await.unwrap();
        let routes: Vec<_> = watch.paths().into_iter().map(|path| (path.route_id, path.component_generation)).collect();
        assert_eq!(routes, [(Some("uu".into()), Some(1)), (Some("cloudflare".into()), Some(1))]);

        selection.update(vec![status("uu", "uu", json!({"state": "failed", "componentGeneration": 4}))]);
        let (watch, mut only) = (Recorder::default(), wanted(&signal, SECOND, &watch));
        only.path.route_id = Some("uu".into());
        only.watch = &watch;
        assert!(selection.connect(only, &target).await.is_err());
        let path = watch.paths().pop().unwrap();
        assert_eq!((path.endpoint_id, path.component_generation), (Some("exit".into()), Some(4)));
    }

    /// 路径公布后、读取拨号端点前组件重启。不能把新端点的拨号记到旧代上。
    #[tokio::test(start_paused = true)]
    async fn a_reported_attempt_never_dials_the_replacement_component() {
        struct Restart<'a>(&'a Selection);
        impl Watch for Restart<'_> {
            fn stage(&self, _: &'static str) {}

            fn path(&self, path: Path) {
                if path.route_id.as_deref() == Some("uu") {
                    assert_eq!(path.component_generation, Some(1));
                    self.0.update(vec![status("uu", "uu", json!({"componentGeneration": 2, "dialPort": 3}))]);
                }
            }
        }
        let selection = pair();
        let (signal, recorder, restart) = (Abort::new(), Recorder::default(), Restart(&selection));
        let request = Wanted { watch: &restart, ..wanted(&signal, SECOND, &recorder) };
        let target = Fake::new([vec![Step::Submit], vec![Step::Submit], vec![Step::Submit]]);
        let (_, chosen) = selection.connect(request, &target).await.unwrap();
        assert_eq!(chosen, 1);
        assert_eq!(target.calls(), [2]);
        assert!(selection.sample()["routes"][0].get("healthy").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn lines_known_to_lack_the_feature_come_last() {
        let selection = pair();
        selection.lock().lines[0].verified(SECOND, Capabilities::default());
        let target = Fake { requires_udp: true, ..Fake::new([vec![Step::Submit], vec![Step::Submit]]) };
        assert_eq!(connect(&selection, &target).await, Ok(1));
        // 不要求能力的 TCP 不受影响。
        selection.change_network(None);
        selection.lock().lines[0].verified(SECOND, Capabilities::default());
        assert_eq!(connect(&selection, &Fake::new([vec![Step::Submit], vec![]])).await, Ok(0));
    }

    /// 离开与失败或接通同时发生时都以离开为准：不再尝试下一条，接通的连接也不交出。
    #[tokio::test(start_paused = true)]
    async fn leaving_wins_over_whatever_happens_at_the_same_time() {
        for connected in [false, true] {
            let selection = pair();
            let (watch, signal) = (Recorder::default(), Abort::new());
            let leave = {
                let signal = signal.clone();
                then(move || signal.abort(Fault::aborted("应用离开")))
            };
            let script =
                if connected { vec![Step::Submit, leave] } else { vec![leave, fail("ECONNRESET", stage::CONNECT)] };
            let target = Fake::new([script, vec![]]);
            let fault = selection.connect(wanted(&signal, SECOND, &watch), &target).await.err().unwrap();
            assert_eq!(fault.to_string(), "应用离开");
            assert_eq!((target.calls(), target.discarded()), (vec![1], 1));
            assert_eq!(selection.lock().opening, [0]);
            let sample = selection.sample();
            assert!(sample["routes"][0].get("healthy").is_none() && !sample.contains_key("activeRouteID"));
        }
    }
}
