//! 规则库文件的校验、替换与在线更新。

use aws_lc_rs::digest::{SHA256, digest};
use serde_json::{Value, json};
use std::{
    fs,
    future::{Future, pending},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;
use wataru_base::{Abort, Fault, Result, clock::Tick};
use wataru_policy::{
    Action, Database, Fetch, Policy, PolicyProfile, Reply, Request,
    address::cidrs,
    database::{BUNDLED_FILE, count_entries, install_database, install_private, read_database, update_database},
    source::{ASSETS, build_release, decode_geoip, local_release},
};

const API: &str = "https://api.github.com/repos/Loyalsoldier/v2ray-rules-dat/releases/";
const DOWNLOAD: &str = "https://release-assets.githubusercontent.com/fixture/";
const OLD: &str = "200001010000";
const NEW: &str = "200101010000";

/// 离开作用域时连同内容删除的状态目录。
struct State(PathBuf);

impl State {
    fn empty() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("wataru-rules-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let directory = std::env::temp_dir().join(name);
        fs::create_dir(&directory).unwrap();
        Self(directory)
    }

    /// 已装有旧版本规则库。
    fn new() -> Self {
        let state = Self::empty();
        install_database(&state.file(), &old().to_string()).unwrap();
        state
    }

    fn file(&self) -> PathBuf {
        self.0.join("rules.json")
    }

    fn names(&self) -> Vec<String> {
        fs::read_dir(&self.0).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect()
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn old() -> Value {
    json!({
        "version": OLD,
        "geosite": { "cn": ["old.test"], "foreign": ["new.test"] },
        "geoip": { "cn": ["192.0.2.0/24"], "foreign": ["203.0.113.0/24"] },
    })
}

fn action(database: &Database, host: &str) -> Action {
    let policy = Policy::new(&PolicyProfile::default(), database).unwrap();
    policy.decide(&Request { host: Some(host), ..Request::default() }).unwrap().action
}

fn version(file: &Path) -> String {
    read_database(Some(file)).unwrap().version().to_owned()
}

/// 上游 protobuf 中一个带长度的字段。
fn field(tag: u8, bytes: &[u8]) -> Vec<u8> {
    [&[tag, u8::try_from(bytes.len()).unwrap()], bytes].concat()
}

fn country(code: &str, networks: &[(&[u8], u8)]) -> Vec<u8> {
    let networks = networks.iter().map(|(ip, length)| field(0x12, &[field(0x0a, ip), vec![0x10, *length]].concat()));
    field(0x0a, &[field(0x0a, code.as_bytes()), networks.collect::<Vec<_>>().concat()].concat())
}

fn v6(text: &str) -> [u8; 16] {
    text.parse::<std::net::Ipv6Addr>().unwrap().octets()
}

/// 一次发行：三个文件与描述它们的元数据。
#[derive(Clone)]
struct Published {
    version: Value,
    files: [Vec<u8>; 3],
}

impl Published {
    /// 公开格式的最小数据集。专属服务商分组不是地理位置；CN 覆盖的地址要从其他地区中扣除。
    fn new() -> Self {
        let geoip = [
            country("FR", &[(&[192, 0, 2, 128], 25), (&v6("2001:db8:2::"), 48)]),
            country("CN", &[(&[203, 0, 113, 0], 24), (&v6("2001:db8:1::"), 48)]),
            country("US", &[(&[192, 0, 2, 0], 25), (&[203, 0, 113, 0], 28)]),
            country("SERVICE", &[(&[198, 51, 100, 0], 24)]),
        ];
        let sites = "new.test\nfull:test.example\nregexp:.*\n";
        Self { version: NEW.into(), files: [sites.into(), "old.test\n".into(), geoip.concat()] }
    }

    fn metadata(&self) -> Value {
        let asset = |(index, data): (usize, &Vec<u8>)| {
            let hash: String = digest(&SHA256, data).as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
            json!({ "id": index + 1, "name": ASSETS[index], "size": data.len(), "digest": format!("sha256:{hash}") })
        };
        json!({ "tag_name": self.version, "assets": self.files.iter().enumerate().map(asset).collect::<Vec<_>>() })
    }
}

/// 收到的一次请求。`asset` 为空时是在取发行元数据。
#[derive(Clone, Debug)]
struct Call {
    asset: Option<&'static str>,
    url: String,
    range: Option<(usize, usize)>,
}

/// 对一次请求的处理；没有特别安排时按发行内容应答。
enum Step {
    Serve,
    /// 状态码、`Content-Range` 和正文。
    Answer(u16, Option<String>, Vec<u8>),
    Fail(Fault),
    Hang,
    WaitFor(Arc<Notify>),
    AtDeadline(Result<()>),
}

/// 内存中的发行服务器，遵守 `Fetch` 对实现的约定。
struct Server<H> {
    metadata: Value,
    files: [Vec<u8>; 3],
    calls: Mutex<Vec<Call>>,
    /// 在途请求数。
    active: AtomicUsize,
    /// 在途的分块请求数，及其最大值。
    parts: AtomicUsize,
    peak: AtomicUsize,
    hook: H,
}

fn serve<H: Fn(&Call) -> Step + Send + Sync>(release: &Published, hook: H) -> Server<H> {
    let (calls, active, parts, peak) = Default::default();
    Server { metadata: release.metadata(), files: release.files.clone(), calls, active, parts, peak, hook }
}

fn content_range(start: usize, end: usize, size: usize) -> String {
    format!("bytes {start}-{end}/{size}")
}

/// 在途期间计入 `0`，请求完成或被丢弃时减去。
struct InFlight<'a>(&'a AtomicUsize);

impl<'a> InFlight<'a> {
    fn new(count: &'a AtomicUsize) -> (Self, usize) {
        let total = count.fetch_add(1, Ordering::SeqCst) + 1;
        (Self(count), total)
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl<H> Server<H> {
    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    /// 域名表各次请求的范围，按起点排列。
    fn ranges(&self) -> Vec<Option<(usize, usize)>> {
        let calls = self.calls.lock().unwrap();
        let mut ranges: Vec<_> =
            calls.iter().filter(|call| call.asset == Some("direct-list.txt")).map(|call| call.range).collect();
        ranges.sort_unstable();
        ranges
    }
}

impl<H: Fn(&Call) -> Step + Send + Sync> Fetch for Server<H> {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        _: &Abort,
        deadline: Tick,
    ) -> impl Future<Output = Result<Reply>> + Send {
        // 其余字段由实现填写，这里再给一份会在线上重复。
        assert!(headers.iter().all(|(name, _)| ["Accept", "Range"].contains(name)), "{headers:?}");
        let header = |name| headers.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string());
        let path = url.strip_prefix(API);
        let id = path.and_then(|path| path.strip_prefix("assets/")).or_else(|| url.strip_prefix(DOWNLOAD));
        let index = id.map(|id| id.parse::<usize>().unwrap() - 1);
        assert!(index.is_some() || path == Some("latest"), "意外的地址 {url}");
        assert_eq!(header("Accept").as_deref(), index.map(|_| "application/octet-stream"));
        let range = header("Range").map(|range| {
            let (start, end) = range.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
            (start.parse().unwrap(), end.parse().unwrap())
        });
        let call = Call { asset: index.map(|index| ASSETS[index]), url: url.to_owned(), range };
        self.calls.lock().unwrap().push(call.clone());
        async move {
            let _active = InFlight::new(&self.active);
            let _part = range.map(|_| {
                let (part, total) = InFlight::new(&self.parts);
                self.peak.fetch_max(total, Ordering::SeqCst);
                part
            });
            tokio::task::yield_now().await;
            let body = index.map_or_else(|| self.metadata.to_string().into_bytes(), |index| self.files[index].clone());
            let final_url = index.map_or_else(|| call.url.clone(), |index| format!("{DOWNLOAD}{}", index + 1));
            let (status, content_range, body) = match (self.hook)(&call) {
                Step::Answer(status, content_range, body) => (status, content_range, body),
                Step::Fail(fault) => return Err(fault),
                Step::Hang => pending().await,
                step => {
                    match step {
                        Step::WaitFor(gate) => gate.notified().await,
                        Step::AtDeadline(result) => {
                            tokio::time::sleep(deadline.saturating_since(Tick::now())).await;
                            result?;
                        }
                        _ => {}
                    }
                    range.map_or((200, None, body.clone()), |(start, end)| {
                        (206, Some(content_range(start, end, body.len())), body[start..=end].to_vec())
                    })
                }
            };
            Ok(Reply { status, content_range, final_url, body })
        }
    }
}

#[tokio::test]
async fn a_complete_release_replaces_the_file_once_and_old_snapshots_stay_usable() {
    let state = State::new();
    let file = state.file();
    let first = read_database(Some(&file)).unwrap();
    let inode = fs::metadata(&file).unwrap().ino();
    let server = serve(&Published::new(), |_| Step::Serve);
    let updated = update_database(&file, &server, &Abort::new()).await.unwrap();
    assert_eq!(server.count(), 4);
    assert_ne!(fs::metadata(&file).unwrap().ino(), inode);
    assert_eq!(state.names(), ["rules.json"]);
    assert_eq!((first.version(), action(&first, "new.test")), (OLD, Action::Proxy));

    // 换一个路径重开，不经过进程内缓存。
    let copy = state.0.join("copy.json");
    fs::copy(&file, &copy).unwrap();
    for handle in [updated, read_database(Some(&copy)).unwrap(), read_database(Some(&file)).unwrap()] {
        assert_eq!(handle.version(), NEW);
        for host in ["new.test", "a.new.test", "test.example", "203.0.113.2", "2001:db8:1::1"] {
            assert_eq!(action(&handle, host), Action::Direct, "{host}");
        }
        for host in ["old.test", "192.0.2.0", "192.0.2.255", "2001:db8:2::1"] {
            assert_eq!(action(&handle, host), Action::Proxy, "{host}");
        }
        for host in ["sub.test.example", "198.51.100.1", "unlisted.test"] {
            assert_eq!(action(&handle, host), Action::Auto, "{host}");
        }
    }
    assert_eq!(update_database(&file, &server, &Abort::new()).await.unwrap().version(), NEW);
    assert_eq!(server.count(), 5, "版本相同只取发行元数据");
}

const KIB: usize = 1024;

/// 域名表恰好为 `size` 字节，用不进入规则库的正则行补足。
fn sized(size: usize) -> Published {
    let (first, last) = ("new.test\nregexp:", "\nlast.test");
    let mut release = Published::new();
    release.files[0] = format!("{first}{}{last}", "x".repeat(size - first.len() - last.len())).into_bytes();
    release
}

#[tokio::test]
async fn an_interrupted_part_is_the_only_one_fetched_again() {
    let state = State::new();
    let file = state.file();
    let size = 5300 * KIB;
    let (interrupted, broken) = (AtomicUsize::new(0), (64 + 512) * KIB);
    let server = serve(&sized(size), |call| match call.range {
        Some((start, _)) if start == broken && interrupted.fetch_add(1, Ordering::SeqCst) == 0 => {
            Step::Fail(Fault::new("ECONNRESET", "aborted"))
        }
        _ => Step::Serve,
    });
    let updated = update_database(&file, &server, &Abort::new()).await.unwrap();
    assert_eq!(action(&updated, "last.test"), Action::Direct);
    let mut expected: Vec<_> = [0].into_iter().chain((64 * KIB..size).step_by(512 * KIB)).collect();
    expected.push(broken);
    expected.sort_unstable();
    assert_eq!(server.ranges().iter().map(|range| range.unwrap().0).collect::<Vec<_>>(), expected);
    // 首块之后的请求直接使用重定向后的地址，同时在途不超过上限。
    let calls = server.calls.lock().unwrap();
    let direct = calls.iter().filter(|call| call.asset == Some("direct-list.txt"));
    let api: Vec<_> = direct.filter(|call| call.url.starts_with(API)).map(|call| call.range).collect();
    assert_eq!(api, [Some((0, 65_535))]);
    assert_eq!(server.peak.load(Ordering::SeqCst), 8);
}

#[tokio::test]
async fn files_are_split_only_beyond_one_part() {
    let first = Some((0, 64 * KIB - 1));
    for (size, expected) in [
        (512 * KIB, vec![None]),
        (512 * KIB + 1, vec![first, Some((64 * KIB, 512 * KIB))]),
        (576 * KIB, vec![first, Some((64 * KIB, 576 * KIB - 1))]),
        (576 * KIB + 1, vec![first, Some((64 * KIB, 576 * KIB - 1)), Some((576 * KIB, 576 * KIB))]),
    ] {
        let state = State::new();
        let server = serve(&sized(size), |_| Step::Serve);
        let updated = update_database(&state.file(), &server, &Abort::new()).await.unwrap();
        assert_eq!(action(&updated, "last.test"), Action::Direct, "{size}");
        assert_eq!(server.ranges(), expected, "{size}");
    }
}

#[tokio::test]
async fn a_server_without_range_support_returns_the_whole_file() {
    let state = State::new();
    let release = sized(1000 * KIB);
    let server = serve(&release, |call| match call.range {
        Some(_) => Step::Answer(200, None, release.files[0].clone()),
        None => Step::Serve,
    });
    let updated = update_database(&state.file(), &server, &Abort::new()).await.unwrap();
    assert_eq!(action(&updated, "last.test"), Action::Direct);
    assert_eq!(server.ranges(), [Some((0, 64 * KIB - 1))]);
}

#[tokio::test]
async fn a_part_that_does_not_match_its_request_is_rejected() {
    type Answer<'a> = &'a (dyn Fn(usize, usize) -> (u16, Option<String>, Vec<u8>) + Sync);
    let state = State::new();
    let release = sized(1000 * KIB);
    let file = &release.files[0];
    let part = |start: usize, end: usize| file[start..=end].to_vec();
    let label = |start, end| Some(content_range(start, end, file.len()));
    let shifted: Answer<'_> = &|start, end| (206, label(start + 1, end), part(start, end));
    let resized: Answer<'_> = &|start, end| (206, Some(content_range(start, end, file.len() + 1)), part(start, end));
    let truncated: Answer<'_> = &|start, end| (206, label(start, end), part(start, end - 1));
    let unlabelled: Answer<'_> = &|start, end| (206, None, part(start, end));
    let misreported: Answer<'_> = &|start, end| (203, label(start, end), part(start, end));
    let whole: Answer<'_> = &|_, _| (200, None, file.clone());
    let next = 64 * KIB;
    for (wrong, answer) in [
        (0, shifted),
        (next, shifted),
        (next, resized),
        (0, truncated),
        (next, truncated),
        (next, unlabelled),
        (next, misreported),
        // 首块之外不能换成整个文件，否则会拼出重复的内容。
        (next, whole),
    ] {
        let server = serve(&release, |call| match call.range {
            Some((start, end)) if start == wrong => {
                let (status, content_range, body) = answer(start, end);
                Step::Answer(status, content_range, body)
            }
            _ => Step::Serve,
        });
        let fault = update_database(&state.file(), &server, &Abort::new()).await.unwrap_err();
        assert_eq!(fault, Fault::plain("规则分块不完整"));
        assert_eq!(version(&state.file()), OLD);
    }
}

type Hook = fn(&Call) -> Step;
type Edit = fn(&mut Server<Hook>);

/// 发行件都以这个状态应答。
fn status(call: &Call, status: u16) -> Step {
    if call.asset.is_some() { Step::Answer(status, None, Vec::new()) } else { Step::Serve }
}

#[tokio::test]
async fn damaged_releases_never_replace_the_last_valid_rules() {
    let state = State::new();
    let file = state.file();
    let before = fs::read(&file).unwrap();
    let release = Published::new();
    let edits: [(Edit, &str); 9] = [
        (|server| server.files[0][0] ^= 1, "规则完整性校验失败：direct-list.txt"),
        (|server| server.metadata["assets"][1]["size"] = 1.into(), "规则完整性校验失败：proxy-list.txt"),
        (|server| server.metadata["assets"][0]["size"] = 0.into(), "缺少规则文件信息"),
        (|server| server.metadata["assets"][2]["id"] = Value::Null, "缺少规则文件信息"),
        (|server| server.metadata["assets"][2]["name"] = "other".into(), "缺少规则文件信息"),
        (|server| server.metadata["tag_name"] = "unversioned".into(), "规则版本无效"),
        (|server| server.metadata["tag_name"] = 200_101_010_000_u64.into(), "规则版本无效"),
        (|server| server.hook = |call| status(call, 304), "获取规则失败：HTTP 304"),
        (|server| server.hook = |call| status(call, 403), "获取规则失败：HTTP 403"),
    ];
    for (edit, message) in edits {
        let mut server = serve(&release, (|_| Step::Serve) as Hook);
        edit(&mut server);
        assert_eq!(update_database(&file, &server, &Abort::new()).await.unwrap_err(), Fault::plain(message));
    }
    let mut truncated = release.clone();
    truncated.files[2].pop();
    let server = serve(&truncated, |_| Step::Serve);
    let fault = update_database(&file, &server, &Abort::new()).await.unwrap_err();
    assert_eq!(fault, Fault::plain("GeoIP 文件无效或版本不受支持"));

    let valid = old();
    let change = |path: &str, value: Value| {
        let mut data = valid.clone();
        *data.pointer_mut(path).unwrap() = value;
        data.to_string()
    };
    let mut packed = valid.clone();
    packed["format"] = "wataru.geo/1".into();
    let mut unknown = valid.clone();
    unknown["format"] = Value::Null;
    for (content, reason) in [
        (change("/version", "".into()), "缺少规则版本"),
        (change("/version", 1.into()), "缺少规则版本"),
        ("null".to_owned(), "缺少规则版本"),
        (unknown.to_string(), "未知规则库格式"),
        (change("/geosite", json!({ "cn": ["bad..test"], "foreign": [] })), "域名格式错误"),
        (change("/geosite/foreign", json!([])), "规则库缺少分类：foreign"),
        (change("/geoip", Value::Null), "规则库缺少分类：cn"),
        (change("/geoip/foreign", json!(["::/129"])), "网段前缀长度无效"),
        (packed.to_string(), "规则库分组不是有效的 Base64"),
        ("{".to_owned(), "不是有效的 JSON"),
    ] {
        let fault = install_database(&file, &content).unwrap_err();
        assert_eq!((fault.code(), fault.field.as_deref()), ("ERR_POLICY_DATABASE", Some("policy")), "{content}");
        assert!(fault.to_string().starts_with(&format!("规则库无效：{reason}")), "{fault}");
    }
    assert_eq!(fs::read(&file).unwrap(), before);
    assert_eq!(state.names(), ["rules.json"]);
    assert_eq!(version(&file), OLD);
    assert_eq!(action(&read_database(Some(&file)).unwrap(), "new.test"), Action::Proxy);
}

#[tokio::test]
async fn a_cancelled_download_has_no_effect_and_a_late_one_cannot_roll_back() {
    let state = State::new();
    let file = state.file();
    // 取消时，在途请求可能以不可重试的错误结束，也可能恰好收全。报告的都是取消原因，收全的内容也不安装。
    for interrupted in [true, false] {
        let signal = Abort::new();
        let server = serve(&Published::new(), |call| {
            if call.asset != Some("geoip.dat") {
                return Step::Serve;
            }
            signal.abort(Fault::aborted("用户取消"));
            if interrupted { Step::Fail(Fault::new("EPIPE", "aborted")) } else { Step::Serve }
        });
        let fault = update_database(&file, &server, &signal).await.unwrap_err();
        assert_eq!(fault, Fault::aborted("用户取消"));
        assert_eq!(server.active.load(Ordering::SeqCst), 0);
        assert_eq!(version(&file), OLD);
        let requests = server.count();
        assert_eq!(update_database(&file, &server, &signal).await.unwrap_err(), fault);
        assert_eq!(server.count(), requests, "已取消时不发请求");
    }

    let (ready, gate) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let slow = {
        let (ready, gate) = (ready.clone(), gate.clone());
        serve(&Published::new(), move |call| {
            if call.asset != Some("geoip.dat") {
                return Step::Serve;
            }
            ready.notify_one();
            Step::WaitFor(gate.clone())
        })
    };
    let update = tokio::spawn({
        let file = file.clone();
        async move { update_database(&file, &slow, &Abort::new()).await }
    });
    ready.notified().await;
    let mut latest = old();
    latest["version"] = "200201010000".into();
    install_database(&file, &latest.to_string()).unwrap();
    gate.notify_one();
    assert_eq!(update.await.unwrap().unwrap().version(), "200201010000");
    assert_eq!(version(&file), "200201010000");
    assert_eq!(action(&read_database(Some(&file)).unwrap(), "old.test"), Action::Direct);
}

#[tokio::test]
async fn only_interrupted_connections_are_retried() {
    let state = State::new();
    let file = state.file();
    for (fault, requests, message) in [
        (Fault::new("ECONNRESET", "aborted"), 4, "获取规则失败：ECONNRESET"),
        (Fault::timed_out("等待规则响应超时"), 4, "获取规则失败：ETIMEDOUT"),
        (Fault::new("EAI_AGAIN", "x"), 4, "获取规则失败：EAI_AGAIN"),
        (Fault::new("ENOTFOUND", "x"), 1, "获取规则失败：ENOTFOUND"),
        // 证书错误不是线路中断，重试也不能绕过它。
        (Fault::new("UNABLE_TO_VERIFY_LEAF_SIGNATURE", "x"), 1, "获取规则失败：UNABLE_TO_VERIFY_LEAF_SIGNATURE"),
        (Fault::plain("规则下载重定向无效"), 1, "规则下载重定向无效"),
    ] {
        let server = serve(&Published::new(), |_| Step::Fail(fault.clone()));
        let failed = update_database(&file, &server, &Abort::new()).await.unwrap_err();
        assert_eq!((failed.code(), &*failed.to_string()), ("", message));
        assert_eq!(server.count(), requests, "{message}");
    }
    assert_eq!(version(&file), OLD);
}

#[tokio::test(start_paused = true)]
async fn the_update_deadline_prevents_retries_and_new_downloads() {
    let state = State::new();
    let file = state.file();
    let timeout = Fault::timed_out("规则更新超时");
    // 元数据在到期时返回：无论需要重试还是下载发行件，都不能发出下一次请求。
    let mut counts = Vec::new();
    for result in [Err(Fault::new("ECONNRESET", "aborted")), Ok(())] {
        let server = serve(&Published::new(), |_| Step::AtDeadline(result.clone()));
        assert_eq!(update_database(&file, &server, &Abort::new()).await.unwrap_err(), timeout);
        counts.push(server.count());
    }
    assert_eq!(counts, [1, 1]);
    assert_eq!(version(&file), OLD);
}

#[tokio::test(start_paused = true)]
async fn the_update_deadline_prevents_new_ranges_after_the_first_part() {
    let state = State::new();
    let file = state.file();
    let server = serve(&sized(1000 * KIB), |call| match call.range {
        Some((0, _)) => Step::AtDeadline(Ok(())),
        _ => Step::Serve,
    });
    let fault = update_database(&file, &server, &Abort::new()).await.unwrap_err();
    assert_eq!(fault, Fault::timed_out("规则更新超时"));
    assert_eq!(server.ranges(), [Some((0, 64 * KIB - 1))]);
    assert_eq!(version(&file), OLD);
}

#[tokio::test(start_paused = true)]
async fn the_final_result_still_wins_at_the_update_deadline() {
    let state = State::new();
    let file = state.file();
    let failure = Fault::plain("规则下载重定向无效");
    let server = serve(&Published::new(), |_| Step::AtDeadline(Err(failure.clone())));
    assert_eq!(update_database(&file, &server, &Abort::new()).await.unwrap_err(), failure);
    let server = serve(&Published::new(), |call| match call.asset {
        Some("geoip.dat") => Step::AtDeadline(Ok(())),
        _ => Step::Serve,
    });
    assert_eq!(update_database(&file, &server, &Abort::new()).await.unwrap().version(), NEW);
    assert_eq!(version(&file), NEW);
}

#[tokio::test(start_paused = true)]
async fn cancellation_and_the_overall_deadline_drop_every_transfer_in_flight() {
    let state = State::new();
    let file = state.file();
    let hang = |call: &Call| if call.asset.is_some() { Step::Hang } else { Step::Serve };
    let server = serve(&Published::new(), hang);
    let signal = Abort::new();
    let cancel = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(server.active.load(Ordering::SeqCst), 3);
        signal.abort(Fault::aborted("用户取消"));
    };
    let (updated, ()) = tokio::join!(update_database(&file, &server, &signal), cancel);
    assert_eq!(updated.unwrap_err().code(), "ABORT_ERR");
    assert_eq!(server.active.load(Ordering::SeqCst), 0);

    let started = Tick::now();
    let fault = update_database(&file, &server, &Abort::new()).await.unwrap_err();
    assert_eq!((fault.code(), &*fault.to_string()), ("ETIMEDOUT", "规则更新超时"));
    assert_eq!(started.elapsed(), Duration::from_secs(150));
    assert_eq!(server.active.load(Ordering::SeqCst), 0);
    assert_eq!(version(&file), OLD);
}

#[tokio::test]
async fn a_read_error_prevents_even_the_metadata_request() {
    let state = State::empty();
    let server = serve(&Published::new(), |_| Step::Serve);
    let fault = update_database(&state.0, &server, &Abort::new()).await.unwrap_err();
    assert_eq!(fault.code(), "EISDIR");
    assert_eq!(server.count(), 0);
}

#[tokio::test]
async fn a_read_error_after_downloading_prevents_replacement() {
    let state = State::new();
    let file = state.file();
    let server = serve(&Published::new(), |call| {
        if call.asset == Some("geoip.dat") {
            fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
            // root 仍能读文件，改用同样无法打开、却能被原子替换的自环链接。
            if fs::File::open(&file).is_ok() {
                fs::remove_file(&file).unwrap();
                std::os::unix::fs::symlink(&file, &file).unwrap();
            }
        }
        Step::Serve
    });
    let fault = update_database(&file, &server, &Abort::new()).await.unwrap_err();
    assert_eq!(read_database(Some(&file)).unwrap_err(), fault);
    if file.is_symlink() {
        assert_eq!(fault.code(), "ELOOP");
        assert_eq!(fs::read_link(&file).unwrap(), file);
    } else {
        assert_eq!(fault.code(), "EACCES");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), old().to_string());
    }
    assert_eq!(state.names(), ["rules.json"]);
}

#[tokio::test]
async fn a_corrupted_file_is_reported_and_can_be_repaired_by_updating() {
    let state = State::new();
    let file = state.file();
    fs::write(&file, "{}").unwrap();
    let fault = read_database(Some(&file)).unwrap_err();
    assert_eq!((fault.code(), &*fault.to_string()), ("ERR_POLICY_DATABASE", "规则库无效：缺少规则版本"));
    let offline = serve(&Published::new(), |_| Step::Fail(Fault::new("ENOTFOUND", "x")));
    assert!(update_database(&file, &offline, &Abort::new()).await.is_err());
    assert_eq!(fs::read(&file).unwrap(), b"{}");
    let server = serve(&Published::new(), |_| Step::Serve);
    assert_eq!(update_database(&file, &server, &Abort::new()).await.unwrap().version(), NEW);
    assert_eq!(version(&file), NEW);
}

#[test]
fn geoip_lists_are_merged_by_region_and_rejected_as_a_whole() {
    let mapped = v6("::ffff:192.0.2.0");
    let list = [
        country("US", &[(&[10, 0, 0, 0], 25), (&[10, 0, 0, 0], 24), (&[10, 0, 1, 0], 24), (&mapped, 120)]),
        country("CN", &[(&[10, 0, 0, 64], 26), (&[10, 0, 1, 0], 25)]),
        country("CN", &[(&[10, 0, 0, 0], 26)]),
        country("FR", &[]),
        // 不是国家代码的分组整个跳过，连内容也不检查。
        field(0x0a, &[field(0x0a, b"GOOGLE"), vec![0xff; 5]].concat()),
    ];
    let groups = decode_geoip(&list.concat()).unwrap();
    assert_eq!(cidrs(&groups.cn), ["10.0.0.0/25", "10.0.1.0/25"]);
    assert_eq!(cidrs(&groups.foreign), ["10.0.0.128/25", "10.0.1.128/25", "::ffff:c000:200/120"]);

    let us = |cidr: &[u8]| field(0x0a, &[field(0x0a, b"US"), cidr.to_vec()].concat());
    let network = |ip: &[u8], rest: &[u8]| us(&field(0x12, &[field(0x0a, ip), rest.to_vec()].concat()));
    let malformed = "GeoIP 文件无效或版本不受支持";
    for (bytes, message) in [
        (vec![0x12, 0], malformed),
        (vec![0x0a, 5, 0x0a], malformed),
        (vec![0x0a, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01], "GeoIP 整数过长"),
        (network(&[10, 0, 0], &[0x10, 8]), malformed),
        (network(&[10, 0, 0, 0], &[]), malformed),
        (network(&[0, 0, 0, 0], &[0x10, 0]), malformed),
        (network(&[10, 0, 0, 0], &[0x10, 8, 0x18, 1]), malformed),
        (network(&[10, 0, 0, 1], &[0x10, 8]), malformed),
        (network(&[10, 0, 0, 0], &[0x10, 33]), "网段前缀长度无效"),
        (country("US", &[(&[10, 0, 1, 0], 24), (&[10, 0, 0, 0], 24)]), malformed),
        (country("US", &[(&v6("2001:db8::"), 32), (&[10, 0, 0, 0], 24)]), malformed),
    ] {
        assert_eq!(decode_geoip(&bytes).unwrap_err().to_string(), message, "{bytes:?}");
    }
}

#[test]
fn only_a_missing_file_means_the_bundled_rules() {
    let state = State::new();
    let below = state.file().join("below-a-file");
    for missing in [None, Some(state.0.join("none.json")), Some(below), Some(PathBuf::new())] {
        let database = read_database(missing.as_deref()).unwrap();
        // 随包规则库在进程内只有一份，版本文本也是同一块内存。
        assert!(std::ptr::eq(database.version(), Database::bundled().version()), "{missing:?}");
    }
    // 存在但读不了不是“没有”，不能悄悄换成随包版本。
    assert_eq!(read_database(Some(&state.0)).unwrap_err().code(), "EISDIR");
}

#[test]
fn installing_creates_parent_directories_and_cleans_up_after_a_failure() {
    let state = State::empty();
    let nested = state.0.join("a/b/rules.json");
    install_database(&nested, &old().to_string()).unwrap();
    assert_eq!(version(&nested), OLD);
    // 目标是非空目录，改名必然失败。
    let occupied = state.0.join("a");
    let fault = install_database(&occupied, &old().to_string()).unwrap_err();
    assert_eq!(fault.code(), "EISDIR");
    assert_eq!(state.names(), ["a"]);
}

#[test]
fn a_local_release_builds_the_documented_file_format() {
    let state = State::empty();
    let release = Published::new();
    fs::write(state.0.join("release.json"), release.metadata().to_string()).unwrap();
    for (name, data) in ASSETS.iter().zip(&release.files) {
        fs::write(state.0.join(name), data).unwrap();
    }
    let built = local_release(&state.0).unwrap();
    assert_eq!(built.version, NEW);
    let text = built.to_json();
    assert_eq!(text, build_release(&release.metadata(), &release.files).unwrap().to_json());
    assert!(
        text.starts_with(&format!(
            "{{\n  \"version\": \"{NEW}\",\n  \"repository\": \"Loyalsoldier/v2ray-rules-dat\",\n"
        ))
    );
    assert!(text.ends_with("\n  }\n}\n"));
    let data: Value = serde_json::from_str(&text).unwrap();
    let keys: Vec<_> = data.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["version", "repository", "digests", "format", "geosite", "geoip"]);
    assert_eq!(data["digests"]["geoip.dat"], release.metadata()["assets"][2]["digest"]);
    assert_eq!(action(&Database::parse(text.as_bytes()).unwrap(), "a.new.test"), Action::Direct);

    fs::remove_file(state.0.join("geoip.dat")).unwrap();
    assert_eq!(local_release(&state.0).unwrap_err().code(), "ENOENT");
}

#[test]
fn entries_are_counted_after_normalization_within_a_size_limit() {
    let release = Published::new();
    let built = build_release(&release.metadata(), &release.files).unwrap().to_json();
    // 两个大陆域名、一个境外域名；大陆网段两族各一个，境外网段相接的合并、与大陆重叠的扣除之后也是两个。
    assert_eq!(count_entries(built.as_bytes(), 1024), Ok(7));
    // 最大的分组是境外网段：首行，两族各一行。
    let largest = format!("{NEW} geoip:foreign\n").len() as u64 + 17 + 1 + 67;
    assert_eq!(count_entries(built.as_bytes(), largest), Ok(7));
    let fault = count_entries(built.as_bytes(), largest - 1).unwrap_err();
    assert_eq!(fault, Fault::plain("规则库分组解开后过大"));
    let damaged = built.replacen("H4sI", "H4sJ", 1);
    assert_eq!(count_entries(damaged.as_bytes(), 1024).unwrap_err(), Fault::plain("规则库分组无法解压"));
    assert!(count_entries(old().to_string().as_bytes(), 1024).is_err(), "没有打包的内容不计数");
    assert_eq!(count_entries(BUNDLED_FILE.as_bytes(), 64 * 1024 * 1024), Ok(135_058 + 90_777));
}

#[test]
fn private_files_are_closed_to_other_users_whatever_the_umask() {
    let state = State::empty();
    let file = state.0.join("a/b/rules.json");
    let installed = install_private(&file, &old().to_string()).unwrap();
    assert_eq!((installed.version(), version(&file)), (OLD, OLD.to_owned()));
    for (path, mode) in [("a", 0o700), ("a/b", 0o700), ("a/b/rules.json", 0o600)] {
        assert_eq!(fs::metadata(state.0.join(path)).unwrap().permissions().mode() & 0o777, mode, "{path}");
    }
}
