//! 测试共用的临时目录。

use std::{
    fs,
    path::{Path, PathBuf},
};

pub struct Directory(PathBuf);

impl Directory {
    pub fn new(name: &str) -> Self {
        // 目录里还要放套接字，macOS 的临时目录已经占去它的长度上限的一半。
        let serial = uuid::Uuid::new_v4().simple().to_string();
        let path = std::env::temp_dir().join(format!("wataru-{name}-{}", &serial[..8]));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
