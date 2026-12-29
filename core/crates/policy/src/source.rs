//! 从公开发行件生成规则库。

use crate::{
    address::{Range, append, subtract},
    archive::{Region, pack, range_text},
    domains::is_space,
};
use aws_lc_rs::digest::{SHA256, digest};
use serde::Serialize;
use serde_json::{Map, Value};
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    fmt::Write,
    future::{Future, poll_fn},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    ops,
    path::Path,
    pin::Pin,
    task::Poll,
    time::Duration,
};
use wataru_base::{
    Abort, Fault, Result,
    abort::AbortOnDrop,
    clock::{Tick, with_deadline},
    config::read_file,
    fault::{RESET, TIMED_OUT},
};

pub use crate::archive::{FORMAT, Regions};

/// 发行数据所在的仓库。
pub const REPOSITORY: &str = "Loyalsoldier/v2ray-rules-dat";
const RELEASES: &str = "https://api.github.com/repos/Loyalsoldier/v2ray-rules-dat/releases/";
/// 用到的三个发行件：大陆域名、境外域名、国家和地区网段。
pub const ASSETS: [&str; 3] = ["direct-list.txt", "proxy-list.txt", "geoip.dat"];

/// 首块较小，用来尽快得到最终下载地址。
const INITIAL: u64 = 64 * 1024;
const PART: u64 = 512 * 1024;
const CONCURRENCY: usize = 8;
const ATTEMPTS: usize = 4;
const DEADLINE: Duration = Duration::from_secs(150);
const ACCEPT: (&str, &str) = ("Accept", "application/octet-stream");

/// 一次 HTTPS GET，由持有网络能力的一侧实现。
///
/// `headers` 只含本次请求特有的字段，`Host` 和 `User-Agent` 由实现填写，GitHub 拒绝没有后者的请求。
/// 实现还负责跟随重定向、不受系统和环境代理影响，并限制等待响应头的时间。正文必须收全：
/// 对端提前结束时报 `ECONNRESET`，不能交回半份内容；状态码不是 2xx 时不必读取正文。
/// 状态码、分块、重试和完整性由本模块检查。
/// `deadline` 是调用方管理的整次更新期限。到期后可以交回就绪的结果，不能再解析、拨号或发出请求。
/// 更新取消、超时或其中一个请求失败时，其余请求的 future 会直接被丢弃，连接须随之关闭。
pub trait Fetch: Send + Sync {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        signal: &Abort,
        deadline: Tick,
    ) -> impl Future<Output = Result<Reply>> + Send;
}

pub struct Reply {
    pub status: u16,
    pub content_range: Option<String>,
    /// 跟随重定向之后的地址。可能是临时签名地址，不写入日志和错误。
    pub final_url: String,
    pub body: Vec<u8>,
}

/// 可以写入文件的规则库内容，尚未经过 [`install_database`](crate::database::install_database) 的校验。
#[derive(Debug, Serialize)]
pub struct Release {
    pub version: String,
    repository: &'static str,
    digests: Map<String, Value>,
    format: &'static str,
    geosite: Regions<Vec<String>>,
    geoip: Regions<Vec<String>>,
}

impl Release {
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("只含字符串，总能序列化") + "\n"
    }
}

fn is_version(text: &str) -> bool {
    text.len() == 12 && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// 已有版本是否不比发行版本旧。其他来源的版本号无法比较，一律视为较旧。
pub(crate) fn is_current(version: &str, release: &str) -> bool {
    is_version(version) && version >= release
}

fn release_version(metadata: &Value) -> Result<&str> {
    metadata["tag_name"].as_str().filter(|text| is_version(text)).ok_or_else(|| Fault::plain("规则版本无效"))
}

fn find_asset<'a>(metadata: &'a Value, name: &str) -> &'a Value {
    let assets = metadata["assets"].as_array().map_or(&[][..], Vec::as_slice);
    assets.iter().find(|asset| asset["name"] == name).unwrap_or(&Value::Null)
}

/// 核对发行件的大小和摘要并转换格式。`files` 与 [`ASSETS`] 同序。
pub fn build_release(metadata: &Value, files: &[Vec<u8>; 3]) -> Result<Release> {
    let version = release_version(metadata)?;
    let mut digests = Map::new();
    for (name, data) in ASSETS.into_iter().zip(files) {
        let asset = find_asset(metadata, name);
        let mut actual = "sha256:".to_owned();
        for byte in digest(&SHA256, data).as_ref() {
            write!(actual, "{byte:02x}").expect("写入内存不会失败");
        }
        if asset["size"] != data.len() || asset["digest"] != actual {
            return Err(Fault::plain(format!("规则完整性校验失败：{name}")));
        }
        digests.insert(name.to_owned(), actual.into());
    }
    let [direct, proxy, geoip] = files;
    let networks = decode_geoip(geoip)?;
    Ok(Release {
        version: version.to_owned(),
        repository: REPOSITORY,
        digests,
        format: FORMAT,
        geosite: Regions {
            cn: pack(version, "geosite", Region::Cn, &site_list(direct)),
            foreign: pack(version, "geosite", Region::Foreign, &site_list(proxy)),
        },
        geoip: Regions {
            cn: pack(version, "geoip", Region::Cn, &range_list(&networks.cn)),
            foreign: pack(version, "geoip", Region::Foreign, &range_list(&networks.foreign)),
        },
    })
}

/// 规则语言只有精确和后缀两种匹配，不执行上游的正则，也不把正则当成普通域名。
fn site_list(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines = text.trim_matches(is_space).lines().filter(|line| !line.starts_with("regexp:"));
    lines.collect::<Vec<_>>().join("\n")
}

fn range_list(ranges: &[Range]) -> String {
    ranges.iter().map(range_text).collect::<Vec<_>>().join("\n")
}

/// 从本地目录生成规则库，用于在隔离环境中复现某一版本。目录内是发行元数据 `release.json` 和三个发行件。
pub fn local_release(directory: &Path) -> Result<Release> {
    let read = |name: &str| read_file(&directory.join(name).to_string_lossy());
    let metadata = serde_json::from_slice(&read("release.json")?);
    let metadata = metadata.map_err(|error| Fault::plain(format!("release.json 不是有效的 JSON：{error}")))?;
    let [direct, proxy, geoip] = ASSETS.map(read);
    build_release(&metadata, &[direct?, proxy?, geoip?])
}

/// 顺序读取 protobuf 字段。
struct Fields<'a>(&'a [u8]);

fn malformed() -> Fault {
    Fault::plain("GeoIP 文件无效或版本不受支持")
}

impl<'a> Fields<'a> {
    fn byte(&mut self) -> Result<u8> {
        let (byte, rest) = self.0.split_first().ok_or_else(malformed)?;
        self.0 = rest;
        Ok(*byte)
    }

    fn tag(&mut self, tag: u8) -> Result<()> {
        if self.byte()? == tag { Ok(()) } else { Err(malformed()) }
    }

    fn varint(&mut self) -> Result<u64> {
        let mut value = 0;
        for shift in (0..=28).step_by(7) {
            let byte = self.byte()?;
            value |= u64::from(byte & 127) << shift;
            if byte < 128 {
                return Ok(value);
            }
        }
        Err(Fault::plain("GeoIP 整数过长"))
    }

    /// 取出一个带长度的字段。
    fn field(&mut self, tag: u8) -> Result<&'a [u8]> {
        self.tag(tag)?;
        let size = self.varint()? as usize;
        let (field, rest) = self.0.split_at_checked(size).ok_or_else(malformed)?;
        self.0 = rest;
        Ok(field)
    }

    fn cidr(&mut self) -> Result<Range> {
        let mut cidr = Fields(self.field(0x12)?);
        let address = cidr.field(0x0a)?;
        let ip = if let Ok(octets) = <[u8; 4]>::try_from(address) {
            IpAddr::from(Ipv4Addr::from(octets))
        } else {
            Ipv6Addr::from(<[u8; 16]>::try_from(address).map_err(|_| malformed())?).into()
        };
        cidr.tag(0x10)?;
        let length = cidr.varint()?;
        if !cidr.0.is_empty() || length == 0 {
            return Err(malformed());
        }
        let range = Range::prefix(ip, length.try_into().unwrap_or(u32::MAX))?;
        if range.first == ip { Ok(range) } else { Err(malformed()) }
    }
}

/// 解析上游的 GeoIPList，得到中国大陆与境外两组有序区间，境外组不含大陆组的地址。
///
/// 只认 `GeoIPList → GeoIP(country_code, cidr*) → CIDR(ip, prefix)`。上游格式有任何变化都整批拒绝，
/// 不让半解析的数据替换上一次的有效索引。
pub fn decode_geoip(bytes: &[u8]) -> Result<Regions<Vec<Range>>> {
    let mut list = Fields(bytes);
    let mut countries = Vec::new();
    // 每个地区只取出当前一个网段，按地址归并后立即合并相邻区间，不在内存中展开上百万条。
    let mut pending = BinaryHeap::new();
    while !list.0.is_empty() {
        let mut country = Fields(list.field(0x0a)?);
        let code = country.field(0x0a)?;
        // 排除 ASN、服务商、PRIVATE 等可能和国家、地区重叠的特殊分组。
        if !matches!(code, [b'A'..=b'Z', b'A'..=b'Z']) || country.0.is_empty() {
            continue;
        }
        let range = country.cidr()?;
        pending.push(Reverse((range.first, countries.len())));
        countries.push((code == b"CN", country, range));
    }
    let (mut cn, mut foreign) = (Vec::new(), Vec::new());
    while let Some(Reverse((_, index))) = pending.pop() {
        let (domestic, country, range) = &mut countries[index];
        append(if *domestic { &mut cn } else { &mut foreign }, *range);
        if country.0.is_empty() {
            continue;
        }
        let next = country.cidr()?;
        if next.first < range.first {
            return Err(malformed());
        }
        *range = next;
        pending.push(Reverse((next.first, index)));
    }
    Ok(Regions { foreign: subtract(&foreign, &cn), cn })
}

/// 下载并生成最新版本；`current` 不比它旧时返回 `None`。整个过程受同一个期限约束。
pub async fn fetch_release(fetch: &impl Fetch, current: Option<&str>, signal: &Abort) -> Result<Option<Release>> {
    let signal = signal.child();
    let _scope = AbortOnDrop::new(signal.clone(), Fault::aborted("规则更新已结束"));
    let work = async |deadline| {
        let source = Source { fetch, signal: &signal, deadline };
        let body = source.get(&format!("{RELEASES}latest"), &[]).await?.body;
        let metadata: Value = serde_json::from_slice(&body)
            .map_err(|error| Fault::plain(format!("规则发行信息不是有效的 JSON：{error}")))?;
        let version = release_version(&metadata)?;
        if current.is_some_and(|current| is_current(current, version)) {
            return Ok(None);
        }
        let files = ASSETS.iter().map(|name| source.download(find_asset(&metadata, name)));
        let files = gather(ASSETS.len(), files).await?.try_into().expect("每个发行件各有一份结果");
        build_release(&metadata, &files).map(Some)
    };
    with_deadline(DEADLINE, |deadline| signal.attempt(work(deadline))).await.ok_or_else(update_timeout)?
}

fn update_timeout() -> Fault {
    Fault::timed_out("规则更新超时")
}

struct Source<'a, F> {
    fetch: &'a F,
    signal: &'a Abort,
    deadline: Tick,
}

impl<F: Fetch> Source<'_, F> {
    /// 线路中断时立即重试，其余失败直接返回。
    async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<Reply> {
        let mut attempt = 1;
        loop {
            if Tick::now() >= self.deadline {
                return Err(update_timeout());
            }
            let fault = match self.fetch.get(url, headers, self.signal, self.deadline).await {
                Ok(reply) if (200..300).contains(&reply.status) => return Ok(reply),
                Ok(reply) => return Err(Fault::plain(format!("获取规则失败：HTTP {}", reply.status))),
                Err(fault) => fault,
            };
            // 取消引发的网络错误不能盖住取消原因。
            self.signal.check()?;
            match fault.code() {
                "" => return Err(fault),
                RESET | TIMED_OUT | "EAI_AGAIN" if attempt < ATTEMPTS => attempt += 1,
                code => return Err(Fault::plain(format!("获取规则失败：{code}"))),
            }
        }
    }

    /// 慢链路上一次 GET 可能超过整个期限。较大的发行件分块下载，只重取中断的分块。
    async fn download(&self, asset: &Value) -> Result<Vec<u8>> {
        let (Some(id), Some(size @ 1..)) = (asset["id"].as_u64(), asset["size"].as_u64()) else {
            return Err(Fault::plain("缺少规则文件信息"));
        };
        let url = format!("{RELEASES}assets/{id}");
        if size <= PART {
            return Ok(self.get(&url, &[ACCEPT]).await?.body);
        }
        let Reply { status, final_url, body: mut file, .. } = self.part(&url, 0..INITIAL, size).await?;
        // 服务器不支持分块，交回了整个文件。
        if status == 200 {
            return Ok(file);
        }
        // 其余分块直接使用首块重定向后的地址，不再逐块经过重定向。
        let starts = (INITIAL..size).step_by(PART as usize);
        let parts = starts.map(|start| self.part(&final_url, start..size.min(start + PART), size));
        for part in gather(CONCURRENCY, parts).await? {
            file.extend(part.body);
        }
        Ok(file)
    }

    async fn part(&self, url: &str, bytes: ops::Range<u64>, size: u64) -> Result<Reply> {
        let range = format!("{}-{}", bytes.start, bytes.end - 1);
        let reply = self.get(url, &[ACCEPT, ("Range", &format!("bytes={range}"))]).await?;
        let whole = reply.status == 200 && bytes.start == 0;
        let partial = reply.status == 206
            && reply.content_range.as_deref() == Some(&*format!("bytes {range}/{size}"))
            && reply.body.len() as u64 == bytes.end - bytes.start;
        if whole || partial { Ok(reply) } else { Err(Fault::plain("规则分块不完整")) }
    }
}

/// 同时推进至多 `limit` 个任务，按原次序返回结果。任一失败立即返回，其余随之丢弃。
async fn gather<T, F: Future<Output = Result<T>>>(limit: usize, tasks: impl Iterator<Item = F>) -> Result<Vec<T>> {
    let mut waiting = tasks.enumerate();
    let mut active: Vec<(usize, Pin<Box<F>>)> = Vec::new();
    let mut done = Vec::new();
    poll_fn(|cx| -> Poll<Result<()>> {
        let mut index = 0;
        loop {
            // 补上的任务排在末尾，本轮稍后就会推进；留到下一轮则没有谁来唤醒它。
            if active.len() < limit
                && let Some((order, task)) = waiting.next()
            {
                active.push((order, Box::pin(task)));
                continue;
            }
            let Some((order, task)) = active.get_mut(index) else { break };
            match task.as_mut().poll(cx) {
                Poll::Pending => index += 1,
                Poll::Ready(result) => {
                    done.push((*order, result?));
                    active.swap_remove(index);
                }
            }
        }
        if active.is_empty() { Poll::Ready(Ok(())) } else { Poll::Pending }
    })
    .await?;
    done.sort_unstable_by_key(|(order, _)| *order);
    Ok(done.into_iter().map(|(_, value)| value).collect())
}
