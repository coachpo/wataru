//! cloudflared 的预检和 Access 登录。

use crate::stage::{Frozen, Puppet, Stage, guard, is_alive, kill};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};
use wataru_base::{Abort, Fault, profile::CloudflareRoute};
use wataru_transports::cloudflare::{check, login};

fn config(helper: &str, state_dir: &str) -> CloudflareRoute {
    CloudflareRoute {
        hostname: "exit.example.test".to_owned(),
        helper: helper.to_owned(),
        state_dir: state_dir.to_owned(),
    }
}

#[tokio::test]
async fn the_check_rejects_everything_but_a_plain_host_name_and_the_bundled_program() {
    let stage = Stage::new();
    let (component, dir) = (stage.cloudflared("cloudflared", ""), stage.path("Cloudflare Access"));
    let good = config(&component.path, &dir);
    check(&good).await.unwrap();
    check(&CloudflareRoute { hostname: "Exit-1.Example.TEST".to_owned(), ..good.clone() }).await.unwrap();

    let long = format!("x.{}", "a".repeat(64));
    let total = ["a".repeat(63).as_str(); 4].join(".");
    for hostname in [
        "",
        "localhost",
        "1.2.3.4",
        "::1",
        "user:pass@site.tld",
        "site.tld:123",
        "https://site.tld",
        "site.tld/path",
        "site..tld",
        "site.tld.",
        "a_b.tld",
        "-hello.tld",
        "hello-.tld",
        "站点.tld",
        "site.tld\n",
        &long,
        &total,
    ] {
        let fault = check(&CloudflareRoute { hostname: hostname.to_owned(), ..good.clone() }).await.unwrap_err();
        assert_eq!((fault.code(), fault.field.as_deref()), ("ERR_CONFIG", Some("hostname")), "{hostname}");
        assert_eq!(fault.to_string(), "请填写 Cloudflare Tunnel 主机名，不带协议、端口或路径。");
    }

    let other = stage.script("other", "echo v26.15.1");
    let failing = stage.script("failing", "echo 'cloudflared version 2026.12.2'; exit 1");
    for (helper, state_dir, message) in [
        (other, &dir, "内置 cloudflared 无法运行，请重新安装应用。"),
        (failing, &dir, "内置 cloudflared 无法运行，请重新安装应用。"),
        (stage.path("missing"), &dir, "内置 cloudflared 无法运行，请重新安装应用。"),
        ("cloudflared".to_owned(), &dir, "缺少内置 cloudflared 或独立的 Access 状态目录。"),
        (good.helper.clone(), &String::new(), "缺少内置 cloudflared 或独立的 Access 状态目录。"),
    ] {
        let fault = check(&config(&helper, state_dir)).await.unwrap_err();
        assert_eq!((fault.code(), fault.to_string().as_str()), ("ERR_CLOUDFLARE_HELPER", message));
    }
    assert!(component.is_idle(), "预检只能查询版本");
    assert!(!Path::new(&dir).exists(), "预检不能建立 Access 状态");
}

/// 守卫和 cloudflared 都已退出并回收。
fn assert_gone((pid, parent): (i32, i32)) {
    assert!(!is_alive(pid) && !is_alive(parent), "登录留下了进程");
}

fn processes(puppet: &Puppet) -> (i32, i32) {
    (puppet.pid(), puppet.parent())
}

#[tokio::test]
async fn login_passes_only_the_application_address_and_reports_the_outcome() {
    let stage = Stage::new();
    let (component, dir) = (stage.cloudflared("cloudflared", ""), stage.path("Cloudflare Access"));
    let config = config(&component.path, &dir);
    let guard = guard();
    for (output, status, code, message) in [
        (None, 0, "", ""),
        (None, 1, "ERR_CLOUDFLARE_LOGIN_FAILED", "Cloudflare Access 验证失败，请检查应用主机名和访问策略后重新登录。"),
        (
            Some("ERR Access denied"),
            1,
            "ERR_CLOUDFLARE_DENIED",
            "Cloudflare Access 验证失败，请检查应用主机名和访问策略后重新登录。",
        ),
        // 只有提示、没有结论时，以退出状态为准。
        (Some("A browser window should have opened at the following URL:"), 0, "", ""),
    ] {
        let signal = Abort::new();
        let work = login(&guard, &config, &signal);
        let script = async {
            let mut puppet = component.started().await;
            assert_eq!(puppet.args(), ["access", "login", "--quiet", "https://exit.example.test"]);
            let env = [("HOME", dir.as_str()), ("LANG", "en_US.UTF-8"), ("PATH", "/usr/bin:/bin")];
            assert!(puppet.env().iter().map(|(name, value)| (name.as_str(), value.as_str())).eq(env));
            let mode = fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "Access 状态只能由本人读取");
            let processes = processes(&puppet);
            puppet.print("synthetic-secret-jwt").await;
            if let Some(line) = output {
                puppet.warn(line).await;
            }
            puppet.exit(status).await;
            processes
        };
        let (result, processes) = tokio::join!(work, script);
        match result {
            Ok(()) => assert_eq!(code, ""),
            Err(fault) => assert_eq!((fault.code(), fault.to_string().as_str()), (code, message)),
        }
        assert_gone(processes);
    }
    // 说明原因后立即退出，守卫同时看到输出和退出，最后一行不能丢。
    let hasty = CloudflareRoute { helper: stage.script("hasty", "echo 'ERR Access denied' >&2; exit 1"), ..config };
    for _ in 0..10 {
        assert_eq!(login(&guard, &hasty, &Abort::new()).await.unwrap_err().code(), "ERR_CLOUDFLARE_DENIED");
    }
}

#[tokio::test]
async fn login_ends_a_waiting_component_when_no_browser_opens() {
    let stage = Stage::new();
    let component = stage.cloudflared("cloudflared", "");
    let config = config(&component.path, &stage.path("Cloudflare Access"));
    let (guard, signal) = (guard(), Abort::new());
    let script = async {
        let mut puppet = component.started().await;
        puppet.warn("Please open the following URL and log in with your Cloudflare account:").await;
        let processes = processes(&puppet);
        puppet.ended().await;
        processes
    };
    let (result, processes) = tokio::join!(login(&guard, &config, &signal), script);
    let fault = result.unwrap_err();
    assert_eq!(fault.code(), "ERR_CLOUDFLARE_BROWSER");
    assert_eq!(fault.to_string(), "无法打开浏览器，请检查默认浏览器后重试。");
    assert_gone(processes);
}

#[tokio::test]
async fn a_cancelled_login_waits_for_every_process() {
    let stage = Stage::new();
    // 忽略 SIGTERM 的 cloudflared 要等守卫强制结束。这里的时钟不走动，不会替它完成。
    let _clock = Frozen::new();
    let component = stage.cloudflared("cloudflared", "trap '' TERM");
    let config = config(&component.path, &stage.path("Cloudflare Access"));
    let (guard, signal) = (guard(), Abort::new());
    let script = async {
        let puppet = component.started().await;
        signal.abort(Fault::aborted("用户离开"));
        let processes = processes(&puppet);
        puppet.ended().await;
        processes
    };
    let (result, processes) = tokio::join!(login(&guard, &config, &signal), script);
    let fault = result.unwrap_err();
    assert_eq!((fault.code(), fault.to_string().as_str()), ("ABORT_ERR", "操作已取消。"));
    assert_gone(processes);

    assert_eq!(login(&guard, &config, &signal).await.unwrap_err().code(), "ABORT_ERR");
    assert!(component.is_idle(), "已经取消的登录不能再启动组件");
}

#[tokio::test]
async fn a_login_whose_guard_dies_reclaims_the_component() {
    let stage = Stage::new();
    let component = stage.cloudflared("cloudflared", "trap '' TERM");
    let config = config(&component.path, &stage.path("Cloudflare Access"));
    let (guard, signal) = (guard(), Abort::new());
    let script = async {
        let puppet = component.started().await;
        let processes = processes(&puppet);
        kill(processes.1);
        processes
    };
    let (result, processes) = tokio::join!(login(&guard, &config, &signal), script);
    let fault = result.unwrap_err();
    assert_eq!(fault.code(), "ERR_CLOUDFLARE_HELPER");
    assert!(fault.unknown, "已经回收组件，但守卫丢失了登录结果");
    assert_gone(processes);
}
