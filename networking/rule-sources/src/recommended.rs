//! 推荐规则：随包快照、已更新的快照与更新。

use crate::release::download;
use aws_lc_rs::digest::{SHA256, digest};
use serde_json::{Map, Value, json};
use std::{
    borrow::Cow,
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    process,
};
use twinferry_base::{Abort, Fault, Result, config::file_fault};
use twinferry_policy::{
    Database,
    database::{BUNDLED_FILE, count_entries, install_private},
    domains::matches_suffix,
    source::{ASSETS, FORMAT, REPOSITORY},
};
use twinferry_tls::Trust;

/// 接管域名由这些预设和用户选择确定，更新分类库不会扩大系统 DNS 的作用范围。
pub const AI: [&str; 12] = [
    "openai.com",
    "chatgpt.com",
    "oaiusercontent.com",
    "oaistatic.com",
    "anthropic.com",
    "claude.ai",
    "claude.com",
    "generativelanguage.googleapis.com",
    "gemini.google.com",
    "ai.google.dev",
    "aistudio.google.com",
    "perplexity.ai",
];
pub const ADS: [&str; 8] = [
    "doubleclick.net",
    "googleadservices.com",
    "googlesyndication.com",
    "adservice.google.com",
    "ads.yahoo.com",
    "ads.twitter.com",
    "adsystem.com",
    "adsrvr.org",
];
pub const DEVELOPMENT: [&str; 7] =
    ["github.com", "github.io", "githubusercontent.com", "githubassets.com", "ghcr.io", "docker.com", "docker.io"];
pub const MEDIA: [&str; 9] = [
    "google.com",
    "googleapis.com",
    "googleusercontent.com",
    "gstatic.com",
    "googlevideo.com",
    "youtube.com",
    "youtube-nocookie.com",
    "youtu.be",
    "ytimg.com",
];
/// 只有明确的大陆域名。不能从 Apple 应用或 CDN 地址推断其他服务也应直连。
pub const APPLE_CN: [&str; 3] = ["apple.com.cn", "apple.cn", "icloud.com.cn"];
const OTHERS: [&str; 7] =
    ["reddit.com", "wikipedia.org", "stackoverflow.com", "bilibili.com", "baidu.com", "taobao.com", "zhihu.com"];

const REQUEST_LIMIT: u64 = 16 * 1024;
const FILE_LIMIT: u64 = 32 * 1024 * 1024;
/// 单个分组解开后的上限。
const GROUP_LIMIT: u64 = 64 * 1024 * 1024;

/// 一份可用的推荐规则。
pub struct Snapshot {
    pub database: Database,
    /// 快照文件内容的 SHA-256。
    pub digest: String,
    /// 使用的是随包版本。
    pub bundled: bool,
}

/// 快照文件的身份，变化说明需要重新读取。文件不存在时使用随包版本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stamp {
    Bundled,
    File { device: u64, inode: u64, modified: (i64, i64), size: u64 },
}

/// 只接受名为 `recommended.json` 的普通文件，不跟随符号链接。
pub fn stamp(file: &Path) -> Result<Stamp> {
    if !file.is_absolute() || file.file_name() != Some(OsStr::new("recommended.json")) {
        return Err(Fault::plain("推荐规则路径无效"));
    }
    let metadata = match fs::symlink_metadata(file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Stamp::Bundled),
        Err(error) => return Err(file_fault(&error, &file.to_string_lossy())),
    };
    if !metadata.is_file() || metadata.size() > FILE_LIMIT {
        return Err(Fault::plain("推荐规则文件无效"));
    }
    Ok(Stamp::File {
        device: metadata.dev(),
        inode: metadata.ino(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        size: metadata.size(),
    })
}

/// 读取快照。文件不存在或不比随包版本新时，返回随包版本。
pub fn load(file: &Path) -> Result<Snapshot> {
    Source::read(file)?.open()
}

/// 选用的快照文件，摘要已核对，分组还没有解开。
struct Source {
    text: Cow<'static, [u8]>,
    version: String,
    bundled: bool,
}

impl Source {
    fn read(file: &Path) -> Result<Self> {
        let bundled = Self {
            text: BUNDLED_FILE.as_bytes().into(),
            version: Database::bundled().version().to_owned(),
            bundled: true,
        };
        if stamp(file)? == Stamp::Bundled {
            return Ok(bundled);
        }
        let text = fs::read(file).map_err(|error| file_fault(&error, &file.to_string_lossy()))?;
        let version = check(&text)?;
        // 应用升级后，随包版本可能比上次更新得到的还新。版本号是定长的时间，按文本比较即可。
        Ok(if version > bundled.version { Self { text: text.into(), version, bundled: false } } else { bundled })
    }

    /// 解开并校验全部分组。
    fn open(&self) -> Result<Snapshot> {
        let database = if self.bundled { Database::bundled() } else { Database::parse(&self.text)? };
        Ok(Snapshot { database, digest: sha256(&self.text), bundled: self.bundled })
    }
}

/// 核对快照文件的来源、格式和摘要，返回版本号。
fn check(text: &[u8]) -> Result<String> {
    let mut data: Map<String, Value> =
        serde_json::from_slice(text).map_err(|error| Fault::plain(format!("推荐规则不是有效的 JSON：{error}")))?;
    let recorded = data.shift_remove("snapshotDigest");
    let field = |name| data.get(name).unwrap_or(&Value::Null);
    let version = field("version").as_str().unwrap_or_default();
    let valid = field("repository") == REPOSITORY
        && field("format") == FORMAT
        && version.len() == 12
        && version.bytes().all(|byte| byte.is_ascii_digit())
        && ASSETS.iter().all(|name| is_digest(&field("digests")[name]))
        && recorded.is_some_and(|recorded| recorded == content_digest(&data));
    if valid { Ok(version.to_owned()) } else { Err(Fault::plain("推荐规则摘要或版本无效")) }
}

/// 快照自身的摘要，覆盖 `snapshotDigest` 之外的全部字段：按文件中的次序写成紧凑的 JSON。
fn content_digest(data: &Map<String, Value>) -> String {
    sha256(&serde_json::to_vec(data).expect("内存中的 JSON 总能写出"))
}

/// 校验并写入一份快照。`content` 是还没有快照摘要的规则库。
fn save(file: &Path, content: &str) -> Result<()> {
    let mut data: Map<String, Value> = serde_json::from_str(content).expect("由本程序生成的规则库");
    data.insert("snapshotDigest".into(), content_digest(&data).into());
    let text = serde_json::to_string_pretty(&data).expect("内存中的 JSON 总能写出") + "\n";
    if text.len() as u64 > FILE_LIMIT {
        return Err(Fault::plain("推荐规则文件过大"));
    }
    // 读取时会拒绝的内容不能写出去。
    count_entries(text.as_bytes(), GROUP_LIMIT)?;
    install_private(file, &text).map(drop)
}

/// 发行清单和快照里摘要的写法。
pub(crate) fn is_digest(value: &Value) -> bool {
    let hex = value.as_str().and_then(|text| text.strip_prefix("sha256:"));
    hex.is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
}

fn sha256(bytes: &[u8]) -> String {
    digest(&SHA256, bytes).as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 首次启用时建议接管的域名，去掉已被其他项包含的子域。
fn domains() -> Vec<&'static str> {
    let sites = [&DEVELOPMENT[..], &MEDIA, &APPLE_CN, &AI, &ADS, &OTHERS].concat();
    let covered = |name: &str| sites.iter().any(|other| *other != name && matches_suffix(name, other));
    sites.iter().copied().filter(|name| !covered(name)).collect()
}

/// 执行一个请求，返回操作之后生效的快照。`trust` 用于核对发行主机的证书。
async fn manage(request: &Value, trust: &Trust, signal: &Abort) -> Result<Value> {
    let file = Path::new(request["path"].as_str().unwrap_or_default());
    let baseline = stamp(file)?;
    match request["action"].as_str() {
        Some("status") => {}
        // 不读取现有的文件，它损坏时也能恢复。
        Some("restore") => save(file, BUNDLED_FILE)?,
        Some("update") => {
            let current = Source::read(file)?.version;
            let port = request["port"].as_u64().and_then(|port| u16::try_from(port).ok()).filter(|port| *port > 0);
            let port = port.ok_or_else(|| Fault::plain("更新代理端口无效"))?;
            let release = download(&current, port, trust, signal).await?;
            // 下载期间用户可能已经恢复默认值，迟到的结果不能盖掉它。
            if stamp(file)? != baseline {
                return Err(Fault::plain("推荐规则已更改，请重新检查"));
            }
            if let Some(release) = release {
                save(file, &release.to_json())?;
            }
        }
        _ => return Err(Fault::plain("未知推荐规则操作")),
    }
    let source = Source::read(file)?;
    let count = count_entries(&source.text, GROUP_LIMIT)?;
    let Snapshot { database, digest, bundled } = source.open()?;
    Ok(json!({
        "ok": true,
        "source": REPOSITORY,
        "url": format!("https://api.github.com/repos/{REPOSITORY}/releases/latest"),
        "version": database.version(),
        "digest": digest,
        "count": count,
        "bundled": bundled,
        "domains": domains(),
    }))
}

/// `twinferry-core recommended`：查询、更新或恢复推荐规则。
pub fn main() -> ! {
    // 失败原因可能含有文件路径或下载地址，只报告概括。
    let failed = |_| json!({ "ok": false, "error": "无法读取或更新推荐规则，请检查更新线路和快照。" });
    let reply = serve().unwrap_or_else(failed);
    let mut output = io::stdout();
    let _ = writeln!(output, "{reply}").and_then(|()| output.flush());
    process::exit(0)
}

#[cfg(test)]
mod tests;

fn serve() -> Result<Value> {
    let mut input = Vec::new();
    io::stdin().take(REQUEST_LIMIT + 1).read_to_end(&mut input)?;
    if input.len() as u64 > REQUEST_LIMIT {
        return Err(Fault::plain("请求过长"));
    }
    let request = serde_json::from_slice(&input).map_err(|error| Fault::plain(format!("请求无效：{error}")))?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(manage(&request, &Trust::bundled(), &Abort::new()))
}
