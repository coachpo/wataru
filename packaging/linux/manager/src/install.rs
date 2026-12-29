//! 命令链接与当前版本的切换。
//!
//! 两个命令共用一个版本指针 `wataru-current`，升级或回退只切换这一个链接，不复制程序，也不改动用户的
//! 配置、身份和旧软件包。链接的位置和目标在各版本之间保持不变。

use crate::package::Package;
use serde_json::{Map, Value, json};
use std::{
    fs, io,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process,
};
use wataru_base::{Fault, Result};
use wataru_process::files::{create_dir, failed};

/// 本产品使用的链接。
struct Links {
    bin: PathBuf,
    active: PathBuf,
    /// 命令链接及其固定的目标。
    commands: [(PathBuf, PathBuf); 2],
    /// 当前版本的软件包目录。
    current: Option<PathBuf>,
}

impl Links {
    /// 任何一处被其他程序占用都不继续。
    fn read(package: &Package) -> Result<Self> {
        let bin = package.local.join("bin");
        let active = package.local.join("opt/wataru-current");
        let current = target(&active)?;
        let commands = ["wataru", "wataru-server"].map(|name| (bin.join(name), active.join("bin").join(name)));
        for (link, to) in &commands {
            // Path 比较忽略尾随斜杠和点，而这些后缀会让命令链接按目录解析。
            if target(link)?.is_some_and(|found| found.as_os_str() != to.as_os_str()) {
                return Err(Fault::plain(format!("命令位置已被其他程序占用：{}", link.display())));
            }
        }
        Ok(Self { bin, active, commands, current })
    }
}

/// 不存在时返回 `None`。
fn target(link: &Path) -> Result<Option<PathBuf>> {
    match fs::read_link(link) {
        Ok(target) => Ok(Some(target)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
            Err(Fault::plain(format!("不是 Wataru 管理的链接：{}", link.display())))
        }
        Err(error) => Err(failed("readlink", link)(error)),
    }
}

/// 通过版本指针本身核对实际目录。旧版有管理脚本，新版用两个命令名分派同一程序。
fn is_package(active: &Path) -> bool {
    active.join("bin/wataru").is_file()
        && (active.join("lib/cli.js").is_file()
            || fs::read_link(active.join("bin/wataru-server")).is_ok_and(|to| to.as_os_str() == "wataru"))
}

/// 把本软件包设为当前版本。
pub fn install(package: &Package) -> Result<Value> {
    let Links { bin, active, commands, current } = Links::read(package)?;
    if current.is_some() && !is_package(&active) {
        return Err(Fault::plain(format!("无法核对原安装，请检查 {}", active.display())));
    }
    create_dir(&bin)?;
    create_dir(&package.local.join("opt"))?;
    let candidate = active.with_added_extension(process::id().to_string());
    symlink(&package.root, &candidate).map_err(failed("symlink", &candidate))?;
    let switched = commands
        .iter()
        .filter(|(link, _)| !link.is_symlink())
        .try_for_each(|(link, to)| symlink(to, link).map_err(failed("symlink", link)))
        .and_then(|()| fs::rename(&candidate, &active).map_err(failed("rename", &active)));
    if switched.is_err() {
        let _ = fs::remove_file(&candidate);
    }
    switched?;
    let mut report = Map::from_iter([("installed".to_owned(), json!(package.root))]);
    report.extend(current.map(|root| ("previous".to_owned(), json!(root.to_string_lossy()))));
    report.insert("bin".to_owned(), json!(bin));
    Ok(report.into())
}

/// 撤销命令链接。配置、身份、账号、日志和软件包目录都保留。
pub fn uninstall(package: &Package) -> Result<Value> {
    let Links { active, commands, current, .. } = Links::read(package)?;
    if current.as_deref().map(Path::as_os_str) != Some(package.root.as_os_str()) {
        return Err(Fault::plain("请用当前安装的版本卸载"));
    }
    for (link, _) in commands.iter().filter(|(link, _)| link.is_symlink()) {
        fs::remove_file(link).map_err(failed("unlink", link))?;
    }
    fs::remove_file(&active).map_err(failed("unlink", &active))?;
    Ok(json!({ "unlinked": package.root }))
}
