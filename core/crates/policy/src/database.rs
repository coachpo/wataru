//! 规则库的读取、缓存与原子替换。
//!
//! 随包规则库嵌在程序里，状态目录中的 `rules.json` 存在时取代它。文件损坏时报错，不悄悄退回随包版本。

use crate::{
    address::{Range, coalesce, parse_range},
    archive::{FORMAT, Region, Regions, count_lines, read_ranges, unpack},
    domains::{SiteGroup, is_blank},
    source::{Fetch, fetch_release, is_current},
};
use aws_lc_rs::rand;
use serde::Deserialize;
use serde_json::Value;
use std::{
    fmt,
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::Path,
    sync::{Arc, LazyLock, Mutex, MutexGuard},
};
use wataru_base::{Abort, Fault, Result, config::file_fault};

/// 随程序发布的规则库文件，与 `core/resources/rules/database.json` 逐字节相同。
pub static BUNDLED_FILE: &str = include_str!("../../../resources/rules/database.json");

const INVALID_DATABASE: &str = "ERR_POLICY_DATABASE";

/// 规则库的不可变快照。克隆只增加引用；文件被替换后，旧句柄仍是完整的旧内容。
#[derive(Clone)]
pub struct Database(Arc<Index>);

struct Index {
    version: String,
    sites: Regions<Group<SiteGroup>>,
    ranges: Regions<Group<Vec<Range>>>,
}

/// 首次使用时才得到内容。只有随包规则库会推迟解压，外部文件在构造前已经全部解开并校验。
type Group<T> = LazyLock<T, Box<dyn FnOnce() -> T + Send>>;

fn ready<T: Send + 'static>(value: T) -> Group<T> {
    LazyLock::new(Box::new(move || value))
}

impl Database {
    /// 随程序发布的规则库。各分组在首次用到时同步解压，最大的一组约需几十毫秒；
    /// 只命中用户规则和内网时一组也不解压。
    pub fn bundled() -> Self {
        #[derive(Deserialize)]
        struct Bundle<'a> {
            version: &'a str,
            #[serde(borrow)]
            geosite: Regions<Vec<&'a str>>,
            #[serde(borrow)]
            geoip: Regions<Vec<&'a str>>,
        }

        fn lazy<T: 'static>(
            version: &'static str,
            kind: &'static str,
            groups: Regions<Vec<&'static str>>,
            read: fn(&str) -> Result<T>,
        ) -> Regions<Group<T>> {
            let group = |region, chunks: Vec<&'static str>| -> Group<T> {
                LazyLock::new(Box::new(move || {
                    unpack(version, kind, region, &chunks, read).expect("随包规则库在构建时已校验")
                }))
            };
            Regions { cn: group(Region::Cn, groups.cn), foreign: group(Region::Foreign, groups.foreign) }
        }

        static BUNDLED: LazyLock<Database> = LazyLock::new(|| {
            let bundle = serde_json::from_str(BUNDLED_FILE).expect("随包规则库是有效的 JSON");
            let Bundle { version, geosite, geoip } = bundle;
            Database(Arc::new(Index {
                version: version.to_owned(),
                sites: lazy(version, "geosite", geosite, read_sites),
                ranges: lazy(version, "geoip", geoip, read_ranges),
            }))
        });
        BUNDLED.clone()
    }

    /// 解析规则库文件的内容，校验全部分组。没有 `format` 字段时，各分组直接是域名或网段的数组。
    pub fn parse(text: &[u8]) -> Result<Self> {
        index(text)
            .map(|index| Self(Arc::new(index)))
            .map_err(|cause| Fault::new(INVALID_DATABASE, format!("规则库无效：{cause}")).with_field("policy"))
    }

    pub fn version(&self) -> &str {
        &self.0.version
    }

    pub(crate) fn sites(&self, region: Region) -> &SiteGroup {
        self.0.sites.get(region)
    }

    pub(crate) fn ranges(&self, region: Region) -> &[Range] {
        self.0.ranges.get(region)
    }
}

impl fmt::Debug for Database {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Database").field(&self.version()).finish()
    }
}

fn read_sites(text: &str) -> Result<SiteGroup> {
    SiteGroup::new(&text.split('\n').collect::<Vec<_>>())
}

fn index(text: &[u8]) -> Result<Index> {
    let data: Value =
        serde_json::from_slice(text).map_err(|error| Fault::plain(format!("不是有效的 JSON：{error}")))?;
    let version = data["version"].as_str().filter(|version| !is_blank(version));
    let version = version.ok_or_else(|| Fault::plain("缺少规则版本"))?;
    let packed = match data.get("format") {
        None => false,
        Some(format) if format == FORMAT => true,
        Some(_) => return Err(Fault::plain("未知规则库格式")),
    };
    let entries = |kind: &str, region: Region| {
        let entries = data[kind][region.name()].as_array().filter(|entries| !entries.is_empty());
        let texts = entries.and_then(|entries| entries.iter().map(Value::as_str).collect::<Option<Vec<_>>>());
        texts.ok_or_else(|| Fault::plain(format!("规则库缺少分类：{}", region.name())))
    };
    let sites = Regions::build(|region| {
        let entries = entries("geosite", region)?;
        let sites =
            if packed { unpack(version, "geosite", region, &entries, read_sites) } else { SiteGroup::new(&entries) };
        sites.map(ready)
    })?;
    let ranges = Regions::build(|region| {
        let entries = entries("geoip", region)?;
        let ranges = if packed {
            unpack(version, "geoip", region, &entries, read_ranges)
        } else {
            entries.into_iter().map(parse_range).collect::<Result<_>>().map(coalesce)
        };
        ranges.map(ready)
    })?;
    Ok(Index { version: version.to_owned(), sites, ranges })
}

/// 打包格式的规则库文件中的条目总数：规范化之后的域名和地址区间，不是原始网段的数量。
/// 任一分组解开后超过 `limit` 字节时报错，不再继续解压。
pub fn count_entries(text: &[u8], limit: u64) -> Result<usize> {
    #[derive(Deserialize)]
    struct Packed {
        geosite: Regions<Vec<String>>,
        geoip: Regions<Vec<String>>,
    }
    let packed: Packed =
        serde_json::from_slice(text).map_err(|error| Fault::plain(format!("规则库格式错误：{error}")))?;
    let groups = [packed.geosite.cn, packed.geosite.foreign, packed.geoip.cn, packed.geoip.foreign];
    groups.iter().map(|chunks| count_lines(chunks, limit)).sum()
}

/// 最近一次读入或写出的外部文件。
type Cache = Option<(Stamp, Database)>;

/// 更新时“重读、比较、安装”全程持有这把锁，较早开始的下载不会盖掉刚装好的新版本。
fn cache() -> MutexGuard<'static, Cache> {
    static CACHE: Mutex<Cache> = Mutex::new(None);
    CACHE.lock().expect("规则库缓存锁")
}

/// 文件内容的标识。原子替换会改变 inode。
#[derive(PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    modified: (i64, i64),
    size: u64,
}

impl Stamp {
    fn of(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            size: metadata.size(),
        }
    }
}

/// 读取外部规则库；没有指定文件或文件不存在时使用随包版本。文件未变时复用已经建好的索引。
pub fn read_database(file: Option<&Path>) -> Result<Database> {
    file.map_or_else(|| Ok(Database::bundled()), |file| read(&mut cache(), file))
}

fn read(cache: &mut Cache, file: &Path) -> Result<Database> {
    let failed = |error: io::Error| file_fault(&error, &file.to_string_lossy());
    let mut source = match File::open(file) {
        Ok(source) => source,
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            return Ok(Database::bundled());
        }
        Err(error) => return Err(failed(error)),
    };
    let stamp = Stamp::of(&source.metadata().map_err(failed)?);
    if let Some((_, database)) = cache.as_ref().filter(|(known, _)| *known == stamp) {
        return Ok(database.clone());
    }
    let mut text = Vec::new();
    source.read_to_end(&mut text).map_err(failed)?;
    let database = Database::parse(&text)?;
    *cache = Some((stamp, database.clone()));
    Ok(database)
}

/// 校验全部分组之后，才在同一目录内替换文件。读者只会见到替换前或替换后的完整内容，失败时旧文件不变。
pub fn install_database(file: &Path, text: &str) -> Result<Database> {
    install(&mut cache(), file, text, 0)
}

/// 同 [`install_database`]，新建的文件和目录只有当前用户可以访问。
pub fn install_private(file: &Path, text: &str) -> Result<Database> {
    install(&mut cache(), file, text, 0o077)
}

/// `mask` 是进程的 umask 之外还要去掉的权限。
fn install(cache: &mut Cache, file: &Path, text: &str, mask: u32) -> Result<Database> {
    let database = Database::parse(text.as_bytes())?;
    let mut nonce = [0; 16];
    rand::fill(&mut nonce).expect("系统随机数可用");
    let mut temp = file.as_os_str().to_owned();
    temp.push(format!(".{:032x}.tmp", u128::from_ne_bytes(nonce)));
    let write = || {
        if let Some(directory) = file.parent() {
            DirBuilder::new().recursive(true).mode(0o777 & !mask).create(directory)?;
        }
        let mut output = OpenOptions::new().write(true).create_new(true).mode(0o666 & !mask).open(&temp)?;
        output.write_all(text.as_bytes())?;
        output.sync_all()?;
        let stamp = Stamp::of(&output.metadata()?);
        fs::rename(&temp, file)?;
        Ok(stamp)
    };
    match write() {
        Ok(stamp) => {
            *cache = Some((stamp, database.clone()));
            Ok(database)
        }
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(file_fault(&error, &file.to_string_lossy()))
        }
    }
}

/// 只允许在线更新修复已确认损坏的内容。读文件失败时无法排除已有更新版本。
fn read_for_update(cache: &mut Cache, file: &Path) -> Result<Option<Database>> {
    match read(cache, file) {
        Ok(database) => Ok(Some(database)),
        Err(fault) if fault.is(INVALID_DATABASE) => Ok(None),
        Err(fault) => Err(fault),
    }
}

/// 在线更新。已是最新版本，或下载期间装入了更新的版本时，返回当前规则库。失败和取消都不改动文件。
pub async fn update_database(file: &Path, fetch: &impl Fetch, signal: &Abort) -> Result<Database> {
    signal.check()?;
    let current = read_for_update(&mut cache(), file)?;
    let release = fetch_release(fetch, current.as_ref().map(Database::version), signal).await?;
    signal.check()?;
    let Some(release) = release else {
        return read_database(Some(file));
    };
    let mut cache = cache();
    if let Some(current) = read_for_update(&mut cache, file)?
        && is_current(current.version(), &release.version)
    {
        return Ok(current);
    }
    install(&mut cache, file, &release.to_json(), 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    /// 站点名等长时，内容的大小相同。
    fn write(path: &Path, site: &str, modified: SystemTime) {
        let mut file = File::create(path).unwrap();
        file.write_all(text(site).as_bytes()).unwrap();
        file.set_modified(modified).unwrap();
    }

    fn text(site: &str) -> String {
        let networks = r#"{"cn":["192.0.2.0/24"],"foreign":["203.0.113.0/24"]}"#;
        format!(r#"{{"version":"test","geosite":{{"cn":["{site}"],"foreign":["b.test"]}},"geoip":{networks}}}"#)
    }

    #[test]
    fn a_file_is_indexed_once_until_it_changes() {
        let file = std::env::temp_dir().join(format!("wataru-cache-{}.json", std::process::id()));
        // 用自己的缓存位：进程共用的那一个会被并行的用例换掉。
        let mut cache = None;
        let same = |a: &Database, b: &Database| Arc::ptr_eq(&a.0, &b.0);
        let installed = install(&mut cache, &file, &text("a.test"), 0).unwrap();
        assert!(same(&installed, &read(&mut cache, &file).unwrap()));

        // 依次只改变大小、修改时间和 inode 中的一项。
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        let later = modified + Duration::from_secs(1);
        let replacement = file.with_extension("new");
        for (path, site, modified) in
            [(&file, "size.test", modified), (&file, "time.test", later), (&replacement, "node.test", later)]
        {
            write(path, site, modified);
            fs::rename(path, &file).unwrap();
            let changed = read(&mut cache, &file).unwrap();
            assert!(changed.sites(Region::Cn).has(site), "{site}");
            assert!(same(&changed, &read(&mut cache, &file).unwrap()));
        }
        assert!(installed.sites(Region::Cn).has("a.test"), "旧句柄仍是完整的旧内容");
        fs::remove_file(&file).unwrap();
        assert!(same(&Database::bundled(), &read(&mut cache, &file).unwrap()));
    }
}
