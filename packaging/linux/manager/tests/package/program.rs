//! 测试用软件包的 `bin/wataru`，与正式成品一样按程序名区分管理命令和出口。

use std::{env, path::Path};

fn main() {
    wataru_process::enter();
    let mut args = env::args();
    let program = args.next().unwrap_or_default();
    match Path::new(&program).file_name().and_then(|name| name.to_str()) {
        Some("wataru-server") => wataru_roles::server::main("wataru-server", args),
        _ => wataru_manager::main(args.collect()),
    }
}
