//! 单元测试用的软件包目录与用户目录。组件都是 sh 脚本，身份取自公开夹具。

use crate::{
    package::{Environment, Package},
    settings::Settings,
};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};
use wataru_roles::identity::Files;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../core/test/fixtures");
/// 公开的测试凭据。
const TOKEN: &str = "_jgluoPAuWfa9knrocl1d8UL95tDSN4u25CmhQnCAzU\n";

pub struct Sandbox {
    pub package: Arc<Package>,
    directory: PathBuf,
}

impl Sandbox {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("manager-unit-{}-{}", process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let directory = env::temp_dir().join(name);
        fs::create_dir_all(directory.join("软件包 A/bin")).unwrap();
        let path = |name: &str| directory.join(name).to_str().unwrap().to_owned();
        let environment = Environment {
            home: path("home"),
            lang: "C.UTF-8".into(),
            term: "dumb".into(),
            config_home: path("config"),
            state_home: path("state"),
        };
        let package = Package::new(directory.join("软件包 A"), environment);
        fs::create_dir_all(&package.state).unwrap();
        Self { package: Arc::new(package), directory }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.directory.join(name)
    }

    /// 以 sh 脚本充当 `bin` 中的组件。
    ///
    /// 由子进程写入：并行的用例正在创建进程时，本进程持有的可写描述符会让紧接着的执行报 `ETXTBSY`。
    pub fn component(&self, name: &str, script: &str) {
        let write = ["-c", "printf %s \"$1\" > \"$0\" && chmod 700 \"$0\""];
        let text = format!("#!/bin/sh\n{script}\n");
        let written = std::process::Command::new("/bin/sh").args(write).arg(self.package.bin(name)).arg(text).status();
        assert!(written.unwrap().success());
    }

    /// 使用公开夹具身份的配置，证书名称为 `localhost`。
    pub fn settings(&self) -> Settings {
        let directory = self.path("identity");
        fs::create_dir_all(&directory).unwrap();
        let Files { cert, key, token, ca } = Files::at(&directory);
        for (from, to) in [("tls-server.pem", cert), ("tls-server-key.pem", key), ("tls-ca.pem", ca)] {
            fs::copy(Path::new(FIXTURES).join(from), to).unwrap();
        }
        fs::write(token, TOKEN).unwrap();
        let mut settings = Settings::defaults(&self.package);
        settings.set("identity", directory.to_str().unwrap());
        settings.set("name", "localhost");
        settings
    }

    /// 启用了连接器的配置。
    pub fn connector_settings(&self) -> Settings {
        let mut settings = self.settings();
        let token = self.path("connector.token");
        fs::write(&token, "synthetic").unwrap();
        settings.set("cloudflare-token", token.to_str().unwrap());
        settings.set("cloudflare", true);
        settings
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}
