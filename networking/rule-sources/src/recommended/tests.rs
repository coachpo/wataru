//! 更新经过真实的 CONNECT 代理和 TLS 网站，主机名与产品访问的相同。

use super::*;
use crate::testing::{CA, LOCALHOST, OTHER_CA, Proxy, Site, Step, Tunnel, field, path, reply};
use std::{
    ops::RangeInclusive,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;
use wataru_base::clock::{Tick, sleep};
use wataru_policy::{Action, Policy, Request};

/// 由 Node 版写出的快照，内容与 [`Published::new`] 相同。
const EARLIER: &str = include_str!("../../tests/fixtures/recommended.json");
const VERSION: &str = "209901010000";
const ASSET_HOST: &str = "https://release-assets.githubusercontent.com/fixture";

/// 离开作用域时连同内容删除的状态目录。
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("wataru-recommended-{}-{}", process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let folder = std::env::temp_dir().join(name);
        fs::create_dir(&folder).unwrap();
        Self(folder)
    }

    fn file(&self) -> PathBuf {
        self.0.join("recommended.json")
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> =
            fs::read_dir(&self.0).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        names.sort_unstable();
        names
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 上游的一次发行。
#[derive(Clone)]
struct Published {
    metadata: Value,
    files: [Vec<u8>; 3],
}

impl Published {
    fn new() -> Self {
        // GeoIPList 里两个国家各一个网段。
        let geoip = *b"\x0a\x0e\x0a\x02CN\x12\x08\x0a\x04\xc0\x00\x02\x00\x10\x18\
                       \x0a\x0e\x0a\x02FR\x12\x08\x0a\x04\xcb\x00\x71\x00\x10\x18";
        let direct = "new.fixture.test\nfull:exact.fixture.test\ngithub.com\ngoogle.com\n";
        Self::of(VERSION, [direct.into(), "else.fixture.test\napple.com.cn\n".into(), geoip.into()])
    }

    fn of(version: &str, files: [Vec<u8>; 3]) -> Self {
        let asset = |(index, data): (usize, &Vec<u8>)| {
            let digest = format!("sha256:{}", sha256(data));
            json!({ "id": index + 1, "name": ASSETS[index], "size": data.len(), "digest": digest })
        };
        let assets: Vec<_> = files.iter().enumerate().map(asset).collect();
        Self { metadata: json!({ "tag_name": version, "assets": assets }), files }
    }

    /// 发行信息直接应答，发行件先重定向到 `redirect` 下的地址。
    fn answer(&self, request: &str, redirect: Option<&str>) -> Step {
        assert_eq!(field(request, "User-Agent"), Some("Wataru"));
        let id = path(request).rsplit('/').next().unwrap();
        if id == "latest" {
            return reply(200, &[], self.metadata.to_string());
        }
        assert_eq!(field(request, "Accept"), Some("application/octet-stream"));
        match redirect {
            Some(redirect) if field(request, "Host") == Some("api.github.com") => {
                reply(302, &[("Location", &format!("{redirect}/{id}"))], "")
            }
            _ => reply(200, &[], &self.files[id.parse::<usize>().unwrap() - 1]),
        }
    }
}

/// 一个网站和通向它的代理。
struct Upstream {
    site: Site,
    proxy: Proxy,
}

impl Upstream {
    async fn new(answer: impl Fn(&str) -> Step + Send + Sync + 'static) -> Self {
        Self::behind(Site::start(answer).await).await
    }

    async fn behind(site: Site) -> Self {
        let port = site.port;
        Self { site, proxy: Proxy::start(move |_| Tunnel::Open(port)).await }
    }

    async fn serving(release: Published, redirect: Option<&'static str>) -> Self {
        Self::new(move |request| release.answer(request, redirect)).await
    }

    fn update(&self, file: &Path) -> Value {
        json!({ "action": "update", "path": file, "port": self.proxy.port })
    }
}

async fn run(request: Value) -> Result<Value> {
    manage(&request, &Trust::from_pem(CA), &Abort::new()).await
}

async fn act(action: &str, file: &Path) -> Result<Value> {
    run(json!({ "action": action, "path": file })).await
}

async fn fault(request: Value) -> String {
    run(request).await.expect_err("操作不应成功").to_string()
}

fn action(snapshot: &Snapshot, host: &str) -> Action {
    let profile = json!({ "mode": "smart", "unknownAction": "proxy" }).into();
    let policy = Policy::new(&profile, &snapshot.database).unwrap();
    policy.decide(&Request { host: Some(host), ..Request::default() }).unwrap().action
}

#[tokio::test]
async fn the_bundled_rules_work_offline_and_asking_creates_nothing() {
    let folder = Folder::new();
    let status = act("status", &folder.file()).await.unwrap();
    assert_eq!(folder.names(), [""; 0]);
    let bundled: Value = serde_json::from_str(BUNDLED_FILE).unwrap();
    assert_eq!(status["version"], bundled["version"]);
    assert_eq!(status["digest"], "3d88734314b8d229a0e344be0bda5bb196b3acf9333989979e240046c6423d96");
    assert_eq!((&status["count"], &status["bundled"]), (&json!(225_835), &json!(true)));
    let expected = [
        "github.com github.io githubusercontent.com githubassets.com ghcr.io docker.com docker.io",
        "google.com googleapis.com googleusercontent.com gstatic.com googlevideo.com youtube.com",
        "youtube-nocookie.com youtu.be ytimg.com apple.com.cn apple.cn icloud.com.cn openai.com chatgpt.com",
        "oaiusercontent.com oaistatic.com anthropic.com claude.ai claude.com ai.google.dev perplexity.ai",
        "doubleclick.net googleadservices.com googlesyndication.com ads.yahoo.com ads.twitter.com adsystem.com",
        "adsrvr.org reddit.com wikipedia.org stackoverflow.com bilibili.com baidu.com taobao.com zhihu.com",
    ];
    let expected: Vec<_> = expected.iter().flat_map(|line| line.split(' ')).collect();
    assert_eq!((expected.len(), &status["domains"]), (42, &json!(expected)));

    let snapshot = load(&folder.file()).unwrap();
    assert!(snapshot.bundled && snapshot.digest == status["digest"]);
    // 没有给出入口时不能更新，也不能改走别的线路。
    assert_eq!(act("update", &folder.file()).await.unwrap_err().to_string(), "更新代理端口无效");
    assert_eq!(act("erase", &folder.file()).await.unwrap_err().to_string(), "未知推荐规则操作");
    assert_eq!(folder.names(), [""; 0]);
}

#[tokio::test]
async fn restoring_writes_a_file_the_previous_release_accepts() {
    let folder = Folder::new();
    let status = act("status", &folder.file()).await.unwrap();
    fs::write(folder.0.join("rules.json"), "local").unwrap();
    assert_eq!(act("restore", &folder.file()).await.unwrap(), status);
    assert_eq!(folder.names(), ["recommended.json", "rules.json"]);
    assert_eq!(fs::read(folder.0.join("rules.json")).unwrap(), b"local");
    // 随包内容之后只多出覆盖全部字段的摘要，其余排版不变。
    let content: Value = serde_json::from_str(BUNDLED_FILE).unwrap();
    let digest = sha256(content.to_string().as_bytes());
    let expected = BUNDLED_FILE.strip_suffix("\n}\n").unwrap().to_owned();
    let expected = format!("{expected},\n  \"snapshotDigest\": \"{digest}\"\n}}\n");
    assert!(fs::read_to_string(folder.file()).unwrap() == expected);
    assert_eq!(fs::metadata(folder.file()).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn snapshots_from_the_previous_release_are_read_and_written_byte_for_byte() {
    let folder = Folder::new();
    fs::write(folder.file(), EARLIER).unwrap();
    let snapshot = load(&folder.file()).unwrap();
    assert_eq!((snapshot.database.version(), snapshot.bundled), (VERSION, false));
    assert_eq!(snapshot.digest, "e3c214c8f3f045008c0867b9fb32dababf88daacf1451e2e334fce84b2970fd5");
    for (host, expected) in [
        ("new.fixture.test", Action::Direct),
        ("a.new.fixture.test", Action::Direct),
        ("exact.fixture.test", Action::Direct),
        ("sub.exact.fixture.test", Action::Proxy),
        ("192.0.2.1", Action::Direct),
        ("203.0.113.1", Action::Proxy),
    ] {
        assert_eq!(action(&snapshot, host), expected, "{host}");
    }

    fs::remove_file(folder.file()).unwrap();
    save(&folder.file(), &content().to_string()).unwrap();
    assert_eq!(fs::read_to_string(folder.file()).unwrap(), EARLIER);
}

/// [`EARLIER`] 中快照摘要以外的内容。
fn content() -> Value {
    let mut data: Map<String, Value> = serde_json::from_str(EARLIER).unwrap();
    data.shift_remove("snapshotDigest").unwrap();
    data.into()
}

/// 版本为 `version`、摘要相符的快照。
fn snapshot(version: &str) -> String {
    let Value::Object(mut data) = content() else { unreachable!() };
    data["version"] = version.into();
    let digest = content_digest(&data);
    data.insert("snapshotDigest".into(), digest.into());
    serde_json::to_string(&data).unwrap()
}

#[tokio::test]
async fn an_older_snapshot_never_replaces_newer_bundled_rules() {
    let folder = Folder::new();
    let status = act("status", &folder.file()).await.unwrap();
    // 分组的首行没有随版本改动，能解开的只有原来的版本。没有被选用的快照不需要解开。
    for version in ["200001010000", Database::bundled().version()] {
        fs::write(folder.file(), snapshot(version)).unwrap();
        assert!(load(&folder.file()).unwrap().bundled, "{version}");
        assert_eq!(act("status", &folder.file()).await.unwrap(), status, "{version}");
    }
    fs::write(folder.file(), snapshot("209901010001")).unwrap();
    assert_eq!(load(&folder.file()).err().unwrap().code(), "ERR_POLICY_DATABASE");
    assert!(act("status", &folder.file()).await.is_err());
}

#[tokio::test]
async fn only_the_expected_regular_file_is_touched() {
    let folder = Folder::new();
    fs::write(folder.0.join("rules.json"), EARLIER).unwrap();
    for path in [folder.0.join("rules.json"), PathBuf::from("recommended.json"), PathBuf::new()] {
        assert_eq!(stamp(&path), Err(Fault::plain("推荐规则路径无效")), "{path:?}");
        assert!(load(&path).is_err() && act("restore", &path).await.is_err(), "{path:?}");
    }
    assert_eq!(stamp(&folder.file()), Ok(Stamp::Bundled));

    let refused = Err(Fault::plain("推荐规则文件无效"));
    symlink(folder.0.join("rules.json"), folder.file()).unwrap();
    assert_eq!(stamp(&folder.file()), refused);
    assert!(act("restore", &folder.file()).await.is_err());
    assert_eq!(fs::read_to_string(folder.0.join("rules.json")).unwrap(), EARLIER);
    fs::remove_file(folder.file()).unwrap();

    fs::create_dir(folder.file()).unwrap();
    assert_eq!(stamp(&folder.file()), refused);
    fs::remove_dir(folder.file()).unwrap();

    let oversized = fs::File::create(folder.file()).unwrap();
    oversized.set_len(FILE_LIMIT).unwrap();
    assert!(matches!(stamp(&folder.file()), Ok(Stamp::File { size: FILE_LIMIT, .. })));
    oversized.set_len(FILE_LIMIT + 1).unwrap();
    assert_eq!(stamp(&folder.file()), refused);
    // 上级不是目录，与文件不存在不同。
    assert_eq!(stamp(&folder.0.join("rules.json/recommended.json")).unwrap_err().code(), "ENOTDIR");
}

#[test]
fn every_replacement_changes_the_stamp_and_only_the_owner_can_read_it() {
    let folder = Folder::new();
    let file = folder.0.join("new/deep/recommended.json");
    let mut stamps = vec![stamp(&file).unwrap()];
    for _ in 0..3 {
        save(&file, &content().to_string()).unwrap();
        let next = stamp(&file).unwrap();
        assert!(!stamps.contains(&next));
        assert_eq!(stamp(&file), Ok(next.clone()));
        stamps.push(next);
    }
    for (path, mode) in [("new", 0o700), ("new/deep", 0o700), ("new/deep/recommended.json", 0o600)] {
        assert_eq!(fs::metadata(folder.0.join(path)).unwrap().permissions().mode() & 0o777, mode, "{path}");
    }
}

#[tokio::test]
async fn an_update_travels_through_the_chosen_entry_only() {
    let folder = Folder::new();
    let upstream = Upstream::serving(Published::new(), Some(ASSET_HOST)).await;
    let updated = run(upstream.update(&folder.file())).await.unwrap();
    let written = fs::read(folder.file()).unwrap();
    assert_eq!(updated["digest"], sha256(&written));
    assert_eq!(
        (&updated["version"], &updated["count"], &updated["bundled"]),
        (&json!(VERSION), &json!(8), &json!(false))
    );
    assert_eq!(folder.names(), ["recommended.json"]);

    // 发行信息一次，三个发行件各经一次重定向。
    assert_eq!(upstream.site.requests().len(), 7);
    let targets = upstream.proxy.targets();
    let (api, assets): (Vec<_>, Vec<_>) = targets.iter().partition(|target| *target == "api.github.com:443");
    // 取得发行信息的连接接着用于其中一个发行件，重定向之后的连接不再使用。
    assert_eq!(api.len(), 3);
    assert!((1..=3).contains(&assets.len()));
    assert!(assets.iter().all(|target| *target == "release-assets.githubusercontent.com:443"));
    let head = &upstream.proxy.heads()[0];
    assert_eq!(*head, "CONNECT api.github.com:443 HTTP/1.1\r\nHost: api.github.com:443\r\nConnection: close\r\n\r\n");

    let snapshot = load(&folder.file()).unwrap();
    assert_eq!((snapshot.bundled, snapshot.digest == updated["digest"]), (false, true));
    assert_eq!(action(&snapshot, "new.fixture.test"), Action::Direct);
    assert_eq!(action(&snapshot, "sub.exact.fixture.test"), Action::Proxy);

    // 已是最新版本时不改写文件。
    let before = stamp(&folder.file());
    assert_eq!(run(upstream.update(&folder.file())).await.unwrap(), updated);
    assert_eq!((stamp(&folder.file()), upstream.site.requests().len()), (before, 8));

    let restored = act("restore", &folder.file()).await.unwrap();
    assert_eq!((&restored["bundled"], &restored["domains"]), (&json!(true), &updated["domains"]));
    assert!(load(&folder.file()).unwrap().bundled);
}

#[tokio::test]
async fn a_failed_update_never_replaces_the_last_valid_snapshot() {
    let folder = Folder::new();
    let file = folder.file();
    fs::write(&file, EARLIER).unwrap();
    let before = stamp(&file);
    let newer = Published::of("209902010000", Published::new().files);

    for (answer, reason) in [
        ("HTTP/1.1 403 Forbidden\r\n\r\n", "更新代理建链失败"),
        ("HTTP/1.1 200 OK\r\n\r\nx", "更新代理建链失败"),
        ("", "获取规则失败：ECONNRESET"),
        ("not a proxy\r\n\r\n", "获取规则失败：HPE_INVALID_CONSTANT"),
    ] {
        let proxy = Proxy::start(move |_| Tunnel::Reply(answer)).await;
        let request = json!({ "action": "update", "path": file, "port": proxy.port });
        assert_eq!(fault(request).await, reason, "{answer:?}");
        assert!(proxy.targets().iter().all(|target| target == "api.github.com:443"), "{answer:?}");
    }

    // 证书受信任，但属于别的主机。
    let release = newer.clone();
    let renamed = Site::presenting(LOCALHOST, move |request| release.answer(request, None)).await;
    let renamed = Upstream::behind(renamed).await;
    let trust = Trust::from_pem(&[CA, OTHER_CA].concat());
    let refused = manage(&renamed.update(&file), &trust, &Abort::new()).await.unwrap_err();
    assert_eq!(refused.to_string(), "获取规则失败：ERR_TLS_CERT_ALTNAME_INVALID");
    assert!(renamed.site.requests().is_empty());
    let upstream = Upstream::serving(newer.clone(), None).await;
    let refused = manage(&upstream.update(&file), &Trust::bundled(), &Abort::new()).await.unwrap_err();
    assert!(refused.to_string().starts_with("获取规则失败：") && upstream.site.requests().is_empty(), "{refused}");

    for (redirect, reason) in [
        ("https://127.0.0.1/private", "规则下载地址不受支持"),
        ("https://raw.githubusercontent.com/fixture", "规则下载地址不受支持"),
        ("https://github.com.example/fixture", "规则下载地址不受支持"),
        ("https://github.com:8443/fixture", "规则下载地址不受支持"),
        ("https://user@github.com/fixture", "规则下载重定向无效"),
        ("http://github.com/fixture", "规则下载重定向无效"),
    ] {
        let upstream = Upstream::serving(newer.clone(), Some(redirect)).await;
        assert_eq!(fault(upstream.update(&file)).await, reason, "{redirect}");
        assert!(upstream.proxy.targets().iter().all(|target| target == "api.github.com:443"), "{redirect}");
    }

    type Edit = fn(&mut Published);
    fn repeat_asset(metadata: &mut Value) {
        let assets = metadata["assets"].as_array_mut().unwrap();
        assets.push(assets[0].clone());
    }
    let edits: [(Edit, &str); 14] = [
        (|release| release.files[1][0] ^= 1, "规则完整性校验失败：proxy-list.txt"),
        (|release| release.metadata["assets"][0]["size"] = (80 * 1024 * 1024).into(), INVALID),
        (|release| release.metadata["assets"][0]["size"] = (64 * 1024 * 1024 + 1).into(), INVALID),
        (|release| release.metadata["assets"][0]["size"] = 0.into(), INVALID),
        (|release| release.metadata["assets"][0]["size"] = "9".into(), INVALID),
        (|release| release.metadata["assets"][1]["digest"] = Value::Null, INVALID),
        (|release| release.metadata["assets"][1]["digest"] = format!("sha256:{}", "A".repeat(64)).into(), INVALID),
        (|release| release.metadata["assets"][2]["name"] = "other".into(), INVALID),
        (|release| release.metadata["assets"][2]["name"] = ASSETS[0].into(), INVALID),
        (|release| repeat_asset(&mut release.metadata), INVALID),
        (|release| release.metadata["assets"] = Value::Null, INVALID),
        (|release| release.metadata = "not a release".into(), INVALID),
        (|release| release.metadata["tag_name"] = "latest".into(), "规则版本无效"),
        (|release| release.metadata["note"] = " ".repeat(1024 * 1024).into(), "推荐规则超过下载上限"),
    ];
    const INVALID: &str = "推荐规则发行清单无效";
    for (index, (edit, reason)) in edits.into_iter().enumerate() {
        let mut release = newer.clone();
        edit(&mut release);
        let upstream = Upstream::serving(release, None).await;
        assert_eq!(fault(upstream.update(&file)).await, reason, "第 {index} 种");
    }
    let broken = Upstream::new(|_| reply(500, &[], "broken")).await;
    assert_eq!(fault(broken.update(&file)).await, "获取规则失败：HTTP 500");
    assert_eq!(broken.site.requests().len(), 1);
    for port in [json!(0), json!(65_536), json!(-1), json!(80.5), json!("80"), Value::Null] {
        let request = json!({ "action": "update", "path": file, "port": port });
        assert_eq!(fault(request).await, "更新代理端口无效", "{port}");
    }

    assert_eq!((stamp(&file), folder.names()), (before, vec!["recommended.json".to_owned()]));
    assert_eq!(fs::read_to_string(&file).unwrap(), EARLIER);
}

#[tokio::test]
async fn an_older_release_is_not_installed() {
    let folder = Folder::new();
    let older = Upstream::serving(Published::of("200001010000", Published::new().files), None).await;
    let current = run(older.update(&folder.file())).await.unwrap();
    assert_eq!((&current["bundled"], folder.names().len(), older.site.requests().len()), (&json!(true), 0, 1));
}

#[tokio::test]
async fn damaged_snapshots_are_reported_and_can_always_be_restored() {
    let folder = Folder::new();
    let file = folder.file();
    let upstream = Upstream::serving(Published::new(), None).await;
    let altered = EARLIER.replace(VERSION, "209912312359");
    let foreign = EARLIER.replace("Loyalsoldier/", "someone/");
    let unsigned = EARLIER.replace("snapshotDigest", "digest");
    let other_format = EARLIER.replace("wataru.geo/1", "wataru.geo/2");
    let mismatch = "推荐规则摘要或版本无效";
    for (content, reason) in [
        (&*altered, mismatch),
        (&foreign, mismatch),
        (&unsigned, mismatch),
        (&other_format, mismatch),
        ("{}", mismatch),
        (BUNDLED_FILE, mismatch),
        ("{", "推荐规则不是有效的 JSON"),
        ("null", "推荐规则不是有效的 JSON"),
        ("", "推荐规则不是有效的 JSON"),
    ] {
        fs::write(&file, content).unwrap();
        for request in [json!({ "action": "status", "path": file }), upstream.update(&file)] {
            let reason_given = fault(request).await;
            assert!(reason_given.starts_with(reason), "{reason_given}");
        }
        assert!(load(&file).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), content);
    }
    assert!(upstream.proxy.targets().is_empty(), "当前版本读不出来时不下载");
    assert_eq!(act("restore", &file).await.unwrap()["bundled"], true);
    assert!(load(&file).unwrap().bundled);
}

#[tokio::test]
async fn a_late_update_cannot_undo_a_restore() {
    let folder = Folder::new();
    let file = folder.file();
    let release = Published::new();
    let (asked, publish) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (arrived, gate) = (asked.clone(), publish.clone());
    let upstream = Upstream::new(move |request| match release.answer(request, None) {
        Step::Reply(reply) if path(request).ends_with("/latest") => {
            arrived.notify_one();
            Step::Held(reply, gate.clone())
        }
        step => step,
    })
    .await;
    let restore = async {
        asked.notified().await;
        let restored = act("restore", &file).await.unwrap();
        publish.notify_one();
        restored
    };
    let (updated, restored) = tokio::join!(run(upstream.update(&file)), restore);
    assert_eq!(updated.unwrap_err().to_string(), "推荐规则已更改，请重新检查");
    assert_eq!(upstream.site.requests().len(), 4, "下载已经完成");
    assert_eq!(act("status", &file).await.unwrap(), restored);
    assert_eq!(folder.names(), ["recommended.json"]);
}

/// 执行一次得不到应答的更新，返回错误和等满十秒的次数。`arrived` 是对方已经收到的请求数。
async fn unanswered(update: Value, arrived: impl Fn() -> usize) -> (String, u32) {
    let (started, mut waits) = (Tick::now(), 0);
    let update = tokio::spawn(fault(update));
    while !update.is_finished() {
        sleep(Duration::from_millis(5)).await;
        // 请求在途时不能跳过时间：那样到期的会是接通线路的期限。
        if arrived() == waits as usize {
            continue;
        }
        waits += 1;
        assert_eq!(arrived(), waits as usize);
        // 分两段跳过，提前放弃的会在第一段之后就结束或再次请求，总时长不足。
        for part in [9, 1] {
            skip(Duration::from_secs(part)).await;
            sleep(Duration::from_millis(50)).await;
            if update.is_finished() || arrived() > waits as usize {
                break;
            }
        }
    }
    let (took, full) = (started.elapsed(), Duration::from_secs(10) * waits);
    assert!(took >= full, "没到期限就放弃了等待：{took:?}");
    assert!(took < full + Duration::from_secs(5), "超过期限仍在等待：{took:?}");
    (update.await.unwrap(), waits)
}

async fn skip(span: Duration) {
    tokio::time::pause();
    tokio::time::advance(span).await;
    tokio::time::resume();
}

#[tokio::test]
async fn a_silent_entry_is_given_up_after_ten_seconds_without_a_retry() {
    let folder = Folder::new();
    let proxy = Proxy::start(|_| Tunnel::Hang).await;
    let request = json!({ "action": "update", "path": folder.file(), "port": proxy.port });
    assert_eq!(unanswered(request, || proxy.targets().len()).await, ("等待更新代理超时".into(), 1));

    // 已经接通之后网站不应答，属于线路问题，按普通下载重试。
    let upstream = Upstream::new(|_| Step::Hang).await;
    let request = upstream.update(&folder.file());
    assert_eq!(unanswered(request, || upstream.site.requests().len()).await, ("获取规则失败：ETIMEDOUT".into(), 4));
}

/// 请求的字节范围。
fn range(request: &str) -> Option<RangeInclusive<usize>> {
    let (start, end) = field(request, "Range")?.strip_prefix("bytes=")?.split_once('-')?;
    Some(start.parse().unwrap()..=end.parse().unwrap())
}

#[tokio::test]
async fn an_update_never_uses_more_than_eight_connections() {
    let folder = Folder::new();
    // 三个文件各需要十几个分块，合计远多于上限。
    let size = 8 * 1024 * 1024;
    let mut release = Published::new();
    for index in 0..3 {
        release.metadata["assets"][index]["size"] = size.into();
    }
    let upstream = Upstream::new(move |request| match range(request) {
        None => release.answer(request, None),
        Some(first) if *first.start() == 0 => {
            let span = format!("bytes 0-{}/{size}", first.end());
            reply(206, &[("Content-Range", &span)], vec![0; first.end() + 1])
        }
        Some(_) => Step::Hang,
    })
    .await;
    let signal = Abort::new();
    let request = upstream.update(&folder.file());
    let trust = Trust::from_pem(CA);
    let waiting = || upstream.site.requests().iter().filter_map(|text| range(text)).filter(|r| *r.start() > 0).count();
    let watch = async {
        while waiting() < 8 {
            sleep(Duration::from_millis(5)).await;
        }
        // 再给多余的请求一些时间。
        sleep(Duration::from_millis(200)).await;
        assert_eq!(waiting(), 8);
        signal.abort(Fault::aborted("控制台已关闭"));
    };
    let (updated, ()) = tokio::join!(manage(&request, &trust, &signal), watch);
    assert_eq!(updated.unwrap_err(), Fault::aborted("控制台已关闭"));
    assert_eq!(folder.names(), [""; 0]);
}
