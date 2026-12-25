//! 测试用的可执行文件，按第一个参数扮演 `subscription download` 或 `recommended`。

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("download") => twinferry_rule_sources::subscription::main(),
        Some("recommended") => twinferry_rule_sources::recommended::main(),
        other => panic!("未知角色 {other:?}"),
    }
}
