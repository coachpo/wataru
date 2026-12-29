//! 链路检查：像普通应用一样经本地入口访问目标，逐步报告进展。
//!
//! 每项检查使用一条新连接。提前匹配到内容也要读完响应，不能把截断的正文判为通过；本地入口自己
//! 返回的错误应答即使状态码与预期相同，也不算目标站点的响应。

use crate::checks::{Checks, Progress, Registration};
use bytes::BytesMut;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::HashSet,
    net::SocketAddr,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpSocket, TcpStream},
    sync::watch,
};
use url::{Position, Url};
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::{Tick, iso, until, within},
    fault::{ABORTED, RESET, TIMED_OUT, Text},
};
use wataru_http1::{Body, BodyReader, HeadReader};
use wataru_tls::{WebTls, received};
use wataru_tunnel::{open::stage, proto::encode_target};

const BUDGET: Duration = Duration::from_secs(75);
/// 代理检查结束后只留短暂的关闭窗口，不能因源站不关连接等满整项期限。
const PROXY_DRAIN: Duration = Duration::from_secs(2);
const HEAD_LIMIT: usize = 16 * 1024;
const TEMPORARY: [&str; 6] = ["ECONNREFUSED", TIMED_OUT, "ENETUNREACH", "EHOSTUNREACH", "EAI_AGAIN", RESET];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub enum Kind {
    #[serde(rename = "TCP")]
    Tcp,
    #[serde(rename = "SOCKS5")]
    Socks5,
    #[serde(rename = "HTTP")]
    Http,
    #[serde(rename = "CONNECT")]
    Connect,
}

struct Case {
    id: String,
    kind: Kind,
    /// 固定 TCP 检查没有网址。
    site: Option<Site>,
}

struct Site {
    url: Url,
    status: u16,
    text: Option<String>,
}

/// 一轮已通过校验的检查。
pub struct Plan {
    pub id: String,
    pub mode: String,
    cases: Vec<Case>,
    budget: Duration,
}

/// 一项检查的进度或结论。没有 `outcome` 的是进度。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    #[serde(rename = "probeID")]
    pub probe_id: String,
    #[serde(rename = "caseID")]
    pub case_id: String,
    pub protocol: Kind,
    pub stage: Text,
    #[serde(rename = "routeID", skip_serializing_if = "Option::is_none")]
    pub route_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_byte: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Succeeded,
    Failed,
    Cancelled,
}

fn failure(code: &'static str) -> Fault {
    Fault::new(code, code)
}

impl Plan {
    /// 校验请求。`fixed` 由正在监听的入口决定：绝不能向固定 TCP 服务误发 HTTP 或 SOCKS 协商字节。
    pub fn parse(request: &Value, fixed: bool) -> Result<Self> {
        let invalid = || failure("ERR_PROBE_CONFIG");
        let id = request["probeID"].as_str().filter(|id| !id.is_empty()).ok_or_else(invalid)?;
        let mode = request["mode"].as_str().unwrap_or_default();
        let cases = request["cases"].as_array().ok_or_else(invalid)?;
        let required: &[Kind] = match (fixed, mode) {
            (true, "fixed") => &[Kind::Tcp],
            (false, "full") => &[Kind::Socks5, Kind::Http, Kind::Connect],
            (false, "quick") => &[Kind::Connect],
            _ => return Err(invalid()),
        };
        let cases: Vec<Case> = cases.iter().map(Case::parse).collect::<Option<_>>().ok_or_else(invalid)?;
        let kinds: HashSet<Kind> = cases.iter().map(|case| case.kind).collect();
        let ids: HashSet<&str> = cases.iter().map(|case| case.id.as_str()).collect();
        let complete = cases.len() == required.len() && required.iter().all(|kind| kinds.contains(kind));
        if !complete || ids.len() != cases.len() {
            return Err(invalid());
        }
        let budget = request["deadlineMs"].as_u64().map_or(BUDGET, Duration::from_millis);
        Ok(Self { id: id.to_owned(), mode: mode.to_owned(), cases, budget })
    }

    pub fn case_count(&self) -> usize {
        self.cases.len()
    }
}

impl Case {
    fn parse(value: &Value) -> Option<Self> {
        let id = value["caseID"].as_str().filter(|id| !id.is_empty())?.to_owned();
        let kind = match value["protocol"].as_str()? {
            "TCP" => Kind::Tcp,
            "SOCKS5" => Kind::Socks5,
            "HTTP" => Kind::Http,
            "CONNECT" => Kind::Connect,
            _ => return None,
        };
        let (url, status, text) = (&value["url"], &value["expectedStatus"], &value["expectedText"]);
        if kind == Kind::Tcp {
            return [url, status, text].iter().all(|field| field.is_null()).then_some(Self { id, kind, site: None });
        }
        let status = if status.is_null() { 200 } else { u16::try_from(status.as_u64()?).ok()? };
        let text = if text.is_null() { None } else { Some(text.as_str()?.to_owned()) };
        let url = site_url(url.as_str()?)?;
        let allowed = match kind {
            Kind::Http => url.scheme() == "http",
            Kind::Connect => url.scheme() == "https",
            _ => true,
        };
        (allowed && (200..=599).contains(&status)).then_some(Self { id, kind, site: Some(Site { url, status, text }) })
    }
}

/// 只接受写明的完整网址。解析库会自动修正缺少 `//` 的输入，检查时不能替用户猜测。
fn site_url(text: &str) -> Option<Url> {
    let rest = ["http://", "https://"].iter().find_map(|scheme| {
        text.get(..scheme.len()).filter(|head| head.eq_ignore_ascii_case(scheme)).map(|_| &text[scheme.len()..])
    })?;
    if rest.starts_with('/') || rest.is_empty() || text.contains(|c: char| c.is_whitespace() || c == '\\') {
        return None;
    }
    let mut url = Url::parse(text).ok()?;
    // OPEN 用一个字节记录域名长度，规范化之后再核对。
    let valid = url.host_str().is_some_and(|host| host.len() <= 255)
        && url.username().is_empty()
        && url.password().is_none()
        && url.port() != Some(0);
    url.set_fragment(None);
    valid.then_some(url)
}

/// 接收进度和结论。
type Reporter = Arc<dyn Fn(&Report) + Send + Sync>;

/// 执行检查所需的环境。
pub struct Runner {
    pub checks: Checks,
    /// 本地入口的可连接地址。
    pub entry: SocketAddr,
    pub web: WebTls,
}

impl Runner {
    /// 依次执行，取消后不再启动剩余检查。每一步进度和结论都交给 `report`，它可能在入口侧的任务里执行，不能阻塞。
    pub async fn run(
        &self,
        plan: &Plan,
        signal: &Abort,
        report: impl Fn(&Report) + Send + Sync + 'static,
    ) -> Vec<Report> {
        let report: Reporter = Arc::new(report);
        let mut results = Vec::new();
        for case in &plan.cases {
            if signal.is_aborted() {
                break;
            }
            let result = self.run_case(plan, case, signal, &report).await;
            report(&result);
            results.push(result);
        }
        results
    }

    async fn run_case(&self, plan: &Plan, case: &Case, signal: &Abort, report: &Reporter) -> Report {
        let started = Tick::now();
        let deadline = started + plan.budget;
        let bounded = signal.child();
        let steps = Steps::start(&plan.id, case, &bounded, report);
        let (outcome, session) = {
            let mut attempt = pin!(self.attempt(case, &steps, &bounded, deadline));
            match until(deadline, attempt.as_mut()).await {
                Some(done) => done,
                None => {
                    bounded.abort(failure(TIMED_OUT));
                    attempt.await
                }
            }
        };
        let status = session.as_ref().and_then(|session| session.status);
        if let Some(session) = session {
            let left = plan.budget.saturating_sub(started.elapsed()).max(Duration::from_millis(1));
            // 固定检查不等目标发言；代理检查则要等前一项释放名额，再开始下一项。
            if case.site.is_none() && !bounded.is_aborted() {
                let signal = bounded.clone();
                tokio::spawn(async move { session.close(left, &signal).await });
            } else {
                session.close(left.min(PROXY_DRAIN), &bounded).await;
            }
        }
        steps.conclude(outcome, bounded.reason(), status, case, started)
    }

    async fn attempt(
        &self,
        case: &Case,
        steps: &Arc<Steps>,
        signal: &Abort,
        deadline: Tick,
    ) -> (Result<Option<bool>>, Option<Session>) {
        let mut session = match self.connect(steps, signal, deadline).await {
            Ok(session) => session,
            Err(fault) => return (Err(fault), None),
        };
        let outcome = signal.attempt(self.exercise(case, steps, &mut session)).await;
        steps.close();
        (outcome, Some(session))
    }

    /// 连接本地入口并等它认出这项检查。
    async fn connect(&self, steps: &Arc<Steps>, signal: &Abort, deadline: Tick) -> Result<Session> {
        let entry = self.entry;
        // 先绑定再连接，入口接入的第一刻就能按四元组认出检查。
        let socket = if entry.is_ipv4() { TcpSocket::new_v4() } else { TcpSocket::new_v6() }?;
        let mut own = entry;
        own.set_port(0);
        socket.bind(own)?;
        let steps = steps.clone();
        let observer = move |progress| steps.advance(progress);
        let mut registration = self.checks.register(socket.local_addr()?, entry, signal, deadline, observer);
        let mut arriving = Box::pin(async move {
            if Tick::now() >= deadline {
                return Err(failure(TIMED_OUT));
            }
            let stream = socket.connect(entry).await.map_err(Fault::from);
            let refused = async {
                match &stream {
                    // 名额已满时入口直接关闭连接。
                    Ok(stream) => {
                        let _ = stream.peek(&mut [0]).await;
                        failure(RESET)
                    }
                    Err(fault) => fault.clone(),
                }
            };
            tokio::select! {
                biased;
                () = registration.claimed() => {}
                fault = refused => return Err(fault),
            }
            Ok(Session { registration, stream, status: None })
        });
        let mut started = false;
        tokio::select! {
            biased;
            reason = signal.aborted() => {
                // 已发起的连接须保留登记到入口认领，不能当作业务。若 LOCAL 回调就取消，则不再发起连接。
                if started {
                    tokio::spawn(arriving);
                }
                Err(reason)
            }
            arrived = async {
                started = true;
                arriving.as_mut().await
            } => arrived,
        }
    }

    async fn exercise(&self, case: &Case, steps: &Steps, session: &mut Session) -> Result<Option<bool>> {
        let Session { stream, status, .. } = session;
        match (&case.site, stream) {
            // 固定检查不收发应用数据，只等入口报告目标是否接通。
            (None, _) if steps.is_settled() => Ok(None),
            (_, Err(fault)) => Err(fault.clone()),
            (None, Ok(_)) => {
                steps.settled().await;
                Ok(None)
            }
            (Some(site), Ok(stream)) => exchange(stream, status, case.kind, site, &self.web).await.map(Some),
        }
    }
}

/// 一项检查的连接。丢弃时中止入口侧的会话。
struct Session {
    registration: Registration,
    /// 固定入口接入后立即建链，失败就复位，可能早于检查侧得知连接成功。原因以入口的报告为准。
    stream: Result<TcpStream>,
    /// 目标站点应答的状态码，读到应答头即记下，之后的中断不影响它。
    status: Option<u16>,
}

impl Session {
    /// 结束连接，等入口释放本地与出口的名额。建立过隧道时礼貌结束，最多等待 `limit`；
    /// 检查被撤销时立即中止入口侧的会话。
    async fn close(self, limit: Duration, signal: &Abort) {
        let Self { registration, stream, .. } = self;
        let ending = async {
            if let Ok(mut stream) = stream
                && registration.handed_over()
            {
                let _ = stream.shutdown().await;
                let mut rest = [0; 4096];
                while stream.read(&mut rest).await.is_ok_and(|count| count > 0) {}
            }
            registration.finished().await;
        };
        if !matches!(within(limit, signal.run(ending)).await, Some(Ok(()))) {
            registration.abort();
            // 撤销通知由驱动限时发送。不能用另一轮排空计时代替实际释放。
            registration.finished().await;
        }
    }
}

/// 收集进度并得出结论。入口每走一步就在自己的任务里推进，不必等检查侧被唤醒。
struct Steps {
    state: Mutex<State>,
    /// 固定检查已有结局：目标接通，或入口报告了失败。
    settled: watch::Sender<bool>,
    signal: Abort,
    observer: Reporter,
}

struct State {
    report: Report,
    /// 应答已经读完，收尾期间的动静不再影响结论。
    closed: bool,
}

impl Steps {
    /// 报告第一步，之后由入口推进。
    fn start(probe_id: &str, case: &Case, signal: &Abort, observer: &Reporter) -> Arc<Self> {
        let report = Report {
            probe_id: probe_id.to_owned(),
            case_id: case.id.clone(),
            protocol: case.kind,
            stage: "LOCAL".into(),
            route_id: None,
            component_generation: None,
            code: None,
            http_status: None,
            result_byte: None,
            outcome: None,
            elapsed_ms: None,
            finished_at: None,
            retryable: None,
        };
        observer(&report);
        Arc::new(Self {
            state: Mutex::new(State { report, closed: false }),
            settled: watch::channel(false).0,
            signal: signal.clone(),
            observer: observer.clone(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("检查进度锁")
    }

    fn advance(&self, progress: Progress) {
        let mut state = self.state();
        if state.closed || state.report.code.is_some() || self.signal.is_aborted() {
            return;
        }
        let report = &mut state.report;
        match progress {
            Progress::Route { route_id, component_generation } => {
                report.route_id = route_id;
                report.component_generation = component_generation;
                return;
            }
            Progress::Stage(stage) => {
                report.stage = stage.into();
                return (self.observer)(report);
            }
            Progress::Failed { stage, code, result } => {
                report.stage = stage;
                report.code = Some(code);
                report.result_byte = result;
            }
            Progress::Connected => report.stage = stage::OPEN.into(),
        }
        self.settled.send_replace(true);
    }

    fn is_settled(&self) -> bool {
        *self.settled.borrow()
    }

    async fn settled(&self) {
        let _ = self.settled.subscribe().wait_for(|settled| *settled).await;
    }

    fn close(&self) {
        self.state().closed = true;
    }

    /// `outcome` 是正文是否包含期望的内容，固定 TCP 检查没有正文。
    fn conclude(
        &self,
        outcome: Result<Option<bool>>,
        interrupted: Option<Fault>,
        status: Option<u16>,
        case: &Case,
        started: Tick,
    ) -> Report {
        let mut report = self.state().report.clone();
        let failed = |fault: Fault| if fault.code().is_empty() { "ERR_PROBE".into() } else { fault.code().to_owned() };
        report.http_status = status;
        let mut code = match (outcome, &case.site) {
            (Err(fault), _) => Some(failed(fault)),
            // 没有进入响应阶段，说明应答来自本地入口而不是目标站点。
            (Ok(Some(_)), _) if report.stage != "RESPONSE" => Some("ERR_PROXY_RESPONSE".into()),
            (Ok(Some(_)), Some(site)) if status != Some(site.status) => Some("ERR_HTTP_STATUS".into()),
            (Ok(Some(false)), _) => Some("ERR_BODY_MISMATCH".into()),
            _ => None,
        };
        // 入口报告的失败比检查侧观察到的断开更接近原因。
        if let Some(reason) = report.code.take() {
            report.http_status = None;
            code = Some(if report.result_byte.is_some() { "ERR_TARGET".to_owned() } else { reason });
        }
        if let Some(reason) = &interrupted {
            code = Some(if reason.is(TIMED_OUT) { TIMED_OUT } else { ABORTED }.to_owned());
        }
        let cancelled = interrupted.is_some_and(|reason| !reason.is(TIMED_OUT));
        report.outcome = Some(match &code {
            _ if cancelled => Outcome::Cancelled,
            Some(_) => Outcome::Failed,
            None => Outcome::Succeeded,
        });
        let temporary = code.as_deref().is_some_and(|code| TEMPORARY.contains(&code));
        report.retryable = Some(report.stage == stage::CONNECT && temporary);
        report.elapsed_ms = Some((started.elapsed().as_secs_f64() * 1000.0).round() as u64);
        report.finished_at = Some(iso(SystemTime::now()));
        report.code = code;
        report
    }
}

/// 经代理访问一次目标站点，返回正文是否包含期望的内容。
///
/// 任何一步失败都把连接留给调用方礼貌结束：突然断开时，晚到的字节会触发复位，出口会把隧道当成截断。
async fn exchange(
    stream: &mut TcpStream,
    status: &mut Option<u16>,
    kind: Kind,
    site: &Site,
    web: &WebTls,
) -> Result<bool> {
    let host = site.url.host_str().expect("已核对主机").trim_matches(['[', ']']);
    if kind != Kind::Http {
        let port = site.url.port_or_known_default().expect("只接受 http 与 https");
        negotiate(stream, kind, &Target::new(host, port)).await?;
    }
    if site.url.scheme() != "https" {
        return visit(stream, status, kind, site).await;
    }
    // 只在本次代理连接内协商目标 TLS，既不借用出口的信任设置，也不在本机解析目标。
    let mut tls = web.connect(stream, host).await?;
    let matched = visit(&mut tls, status, kind, site).await;
    let _ = tls.shutdown().await;
    matched
}

/// 发出请求并读完应答。读到应答头即记下 `status`。
async fn visit(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    status: &mut Option<u16>,
    kind: Kind,
    Site { url, text, .. }: &Site,
) -> Result<bool> {
    let authority = &url[Position::BeforeHost..Position::AfterPort];
    let path = if kind == Kind::Http { url.as_str() } else { &url[Position::BeforePath..Position::AfterQuery] };
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nAccept-Encoding: identity\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    let mut input = BytesMut::new();
    let mut reader = HeadReader::new(Some(HEAD_LIMIT));
    let head = loop {
        if let Some(head) = reader.response(&mut input, "GET")? {
            break head;
        }
        if received(stream.read_buf(&mut input).await)? == 0 {
            return Err(Fault::new(RESET, "目标没有返回应答"));
        }
    };
    *status = Some(head.status);
    let body = BodyReader::new(head.framing, Some(HEAD_LIMIT));
    search(stream, input, body, text.as_deref().unwrap_or_default().as_bytes()).await
}

/// 读完正文并查找期望的内容，只保留可能跨块匹配的尾部。
async fn search(
    stream: &mut (impl AsyncRead + Unpin),
    mut input: BytesMut,
    mut body: BodyReader,
    needle: &[u8],
) -> Result<bool> {
    let incomplete = |_| failure("ERR_INCOMPLETE_RESPONSE");
    let mut matched = needle.is_empty();
    let mut tail = Vec::new();
    loop {
        let part = match body.next(&mut input).map_err(incomplete)? {
            Some(part) => part,
            None if received(stream.read_buf(&mut input).await).map_err(incomplete)? > 0 => continue,
            None => body.finish().map_err(incomplete)?,
        };
        let Body::Data(data) = part else { return Ok(matched) };
        if !matched {
            tail.extend_from_slice(&data);
            matched = tail.windows(needle.len()).any(|window| window == needle);
            tail.drain(..tail.len().saturating_sub(needle.len() - 1));
        }
    }
}

async fn negotiate(stream: &mut (impl AsyncRead + AsyncWrite + Unpin), kind: Kind, target: &Target) -> Result<()> {
    if kind == Kind::Socks5 {
        stream.write_all(&[5, 1, 0]).await?;
        let mut method = [0; 2];
        stream.read_exact(&mut method).await?;
        if method != [5, 0] {
            return Err(failure("ERR_SOCKS_METHOD"));
        }
        // 直接发送域名，由入口决定在哪里解析。入口固定回复 IPv4 绑定地址。
        stream.write_all(&[&[5, 1, 0][..], &encode_target(target)?].concat()).await?;
        let mut reply = [0; 10];
        stream.read_exact(&mut reply).await?;
        return if let [5, 0, _, 1, ..] = reply { Ok(()) } else { Err(failure("ERR_SOCKS_CONNECT")) };
    }
    stream.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes()).await?;
    let mut reply = Vec::new();
    // 应答很短，逐字节读取就不会多读到隧道内的数据。
    while !reply.ends_with(b"\r\n\r\n") {
        reply.push(stream.read_u8().await?);
        if reply.len() > HEAD_LIMIT {
            return Err(failure("ERR_PROXY_CONNECT"));
        }
    }
    if reply.starts_with(b"HTTP/1.1 200 ") { Ok(()) } else { Err(failure("ERR_PROXY_CONNECT")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::net::TcpListener;
    use wataru_tls::Trust;

    /// 入口走到哪一步，紧接着的取消就从哪一步算起，不等检查侧的任务被唤醒。
    #[tokio::test]
    async fn a_step_is_reported_before_whatever_follows_it() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (checks, entry) = (Checks::default(), listener.local_addr().unwrap());
        let runner = Runner { checks: checks.clone(), entry, web: WebTls::new(&Trust::bundled()) };
        let case = json!({"caseID": "c", "protocol": "CONNECT", "url": "https://a.test/"});
        let plan = Plan::parse(&json!({"probeID": "p", "mode": "quick", "cases": [case]}), false).unwrap();
        let (seen, signal) = (Arc::new(Mutex::new(Vec::new())), Abort::new());
        let (log, own) = (seen.clone(), signal.clone());
        let running = tokio::spawn(async move {
            runner.run(&plan, &own, move |step| log.lock().unwrap().push(step.stage.to_string())).await
        });
        let (_stream, peer) = listener.accept().await.unwrap();
        let check = checks.claim(peer, entry).unwrap();
        check.report(Progress::Stage(stage::CONNECT));
        assert_eq!(*seen.lock().unwrap(), ["LOCAL", stage::CONNECT]);
        signal.abort(Fault::aborted("取消"));
        // 取消之后的动静不再算进度。
        check.report(Progress::Stage(stage::AUTH));
        check.supervise(async {}).await;
        let results = running.await.unwrap();
        assert_eq!((results[0].stage.as_ref(), results[0].outcome), (stage::CONNECT, Some(Outcome::Cancelled)));
        assert_eq!(*seen.lock().unwrap(), ["LOCAL", stage::CONNECT, stage::CONNECT]);
    }
}
