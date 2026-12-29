//! 用真实子进程检查组件的监管。假组件见 `stage`，守卫就是产品的守卫。

mod cloudflare;
mod connector;
mod deadlines;
mod interleaving;
mod pool;
mod sharing;
mod stage;
mod uu;

/// 不是用例。其他用例以它为入口重新执行测试程序，充当守卫、假组件或监管者；正常运行时直接返回。
#[test]
fn role() {
    let mut args = std::env::args().skip_while(|arg| arg != "--").skip(1);
    match args.next().as_deref() {
        None => {}
        Some("guard") => wataru_transports::cloudflare::guard(args),
        Some("puppet") => stage::puppet(args),
        Some("owner") => stage::owner(args),
        Some(role) => panic!("未知角色 {role}"),
    }
}
