//! 测试用软件包的 `bin/wataru`，与正式成品一样按程序名区分管理命令和出口。
//!
//! 以 `wataru-identity` 为名时代替签发工具，每次生成一套只对 127.0.0.1 有效的身份。

use std::{env, fs, path::Path};
use wataru_tls::BridgeIdentity;

fn main() {
    wataru_base::process::enter();
    let mut args = env::args();
    let program = args.next().unwrap_or_default();
    match Path::new(&program).file_name().and_then(|name| name.to_str()) {
        Some("wataru-server") => wataru_server::main(args),
        Some("wataru-identity") => issue(),
        _ => wataru_manager::main(args.collect()),
    }
}

fn issue() {
    let BridgeIdentity { key, cert, .. } = BridgeIdentity::create();
    for (file, pem) in [("ca.pem", &cert), ("server-chain.pem", &cert), ("server-key.pem", &key)] {
        fs::write(file, pem).expect("身份目录可写");
    }
}
