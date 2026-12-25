//! 文件操作。新建的目录和文件都只有本用户可以访问。

use std::{
    fs::{DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
};
use twinferry_base::{Fault, Result, config::file_fault};

/// 说明哪个操作在哪个路径上失败，例如 `EACCES: permission denied, mkdir '/path'`。
pub fn failed(call: &str, path: &Path) -> impl Fn(io::Error) -> Fault {
    let path = path.display().to_string();
    move |error| {
        let fault = file_fault(&error, &path);
        let message = fault.message.replacen(", open '", &format!(", {call} '"), 1);
        fault.with_message(message)
    }
}

/// 已有的目录保持原样。
pub fn create_dir(path: &Path) -> Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path).map_err(failed("mkdir", path))
}

/// 独占创建，不覆盖已有文件。
pub fn write_new(path: &Path, text: &str) -> Result<()> {
    let mut file =
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).map_err(failed("open", path))?;
    file.write_all(text.as_bytes()).map_err(failed("write", path))
}

/// 每次写入都追加到末尾：监管者与组件共用同一份日志。
pub fn open_log(path: &Path) -> Result<File> {
    OpenOptions::new().append(true).create(true).mode(0o600).open(path).map_err(failed("open", path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_name_the_operation_and_the_path() {
        let fault = create_dir(Path::new("/proc/nonexistent")).unwrap_err();
        assert_eq!(
            (fault.code(), &*fault.message),
            ("ENOENT", "ENOENT: no such file or directory, mkdir '/proc/nonexistent'")
        );
    }
}
