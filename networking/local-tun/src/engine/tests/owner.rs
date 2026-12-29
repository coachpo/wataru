//! 归属查询助手的查询、作废与退避。

use super::{
    super::owner::{Owners, Proof},
    *,
};
use rustix::process::{Pid, test_kill_process};
use std::{cell::Cell, time::Duration};
use tokio::time::sleep;
use wataru_base::clock::Tick;

const PROOF: Proof = Proof { pid: 800, opened_at: 1111 };

/// 一组查询。时间由用例推进，应答的期限仍按实际时间计算。
struct Desk {
    owners: Owners,
    time: Rc<Cell<f64>>,
}

impl Desk {
    fn new(helper: PathBuf) -> Self {
        let time = Rc::<Cell<f64>>::default();
        let clock = time.clone();
        // 启动助手也算在应答的期限里，机器繁忙时可能要几秒。只有专门考察期限的用例会等到它。
        let owners = Owners::new(Some(helper), Rc::new(move || clock.get())).with_timeout(Duration::from_secs(30));
        Self { owners, time }
    }

    async fn verify(&self, peer: u16) -> bool {
        self.owners.verify(PROOF, 12001, peer).await
    }

    async fn identify(&self) -> Owner {
        let [source, target] =
            ["[fd00::2]:52000", "[fd7a:7761:7461:7275::9]:443"].map(|address| address.parse().unwrap());
        self.owners.identify(source, target, 1234).await
    }

    fn advance(&self, ms: f64) {
        self.time.set(self.time.get() + ms);
    }
}

/// 等到助手已经结束并被收回。
async fn gone(pid: Pid) {
    let started = Tick::now();
    while test_kill_process(pid).is_ok() {
        assert!(started.elapsed() < Duration::from_secs(30), "助手仍在运行");
        sleep(Duration::from_millis(5)).await;
    }
}

fn lines(path: PathBuf) -> Vec<String> {
    fs::read_to_string(path).unwrap_or_default().lines().map(str::to_owned).collect()
}

/// 把查询的目标端口追加到日志，然后执行 `rest`。
fn logging(rest: &str) -> String {
    format!("p=${{q##*'\"port\":'}}; p=${{p%%,*}}; echo \"$p\" >> \"$0.log\"\n{rest}")
}

#[tokio::test(flavor = "local")]
async fn a_cancelled_verification_in_the_queue_never_reaches_the_helper() {
    let folder = Folder::new();
    let desk = Desk::new(folder.helper(&logging(r#"echo '{"verified":true}'"#)));
    assert!(desk.verify(52000).now_or_never().is_none());
    assert!(desk.verify(52001).await);
    assert_eq!(lines(folder.file("helper.log")), ["52001"]);
}

#[tokio::test(flavor = "local")]
async fn a_late_answer_voids_everything_in_flight_and_nothing_is_sent_twice() {
    let folder = Folder::new();
    let helper = folder.helper(&logging(r#"[ "$p" = 52002 ] && echo '{"verified":true}'"#));
    let mut desk = Desk::new(helper);
    let limit = Duration::from_secs(3);
    desk.owners = desk.owners.with_timeout(limit);
    let started = Tick::now();
    let (first, second) = tokio::join!(desk.verify(52000), desk.verify(52001));
    assert!(!first && !second);
    assert!(started.elapsed() >= limit);
    assert!(!desk.verify(52002).await, "退避期间不启动新的助手");
    desk.advance(99.0);
    assert!(!desk.verify(52002).await);
    desk.advance(1.0);
    assert!(desk.verify(52002).await);
    assert_eq!(lines(folder.file("helper.log")), ["52000", "52001", "52002"]);
}

#[tokio::test(flavor = "local")]
async fn repeated_failures_back_off_up_to_a_limit_and_one_answer_resets_it() {
    let folder = Folder::new();
    let helper = folder.helper(&logging(r#"[ -e "$0.ok" ] || exit 0; echo '{"verified":true}'"#));
    let desk = Desk::new(helper);
    let mut attempts = 0;
    for wait in [100.0, 200.0, 400.0, 800.0, 1600.0, 3200.0, 5000.0, 5000.0] {
        assert!(!desk.verify(52000).await);
        attempts += 1;
        desk.advance(wait - 1.0);
        assert!(!desk.verify(52000).await);
        assert_eq!(lines(folder.file("helper.log")).len(), attempts, "{wait}");
        desk.advance(1.0);
    }
    fs::write(folder.file("helper.ok"), "").unwrap();
    assert!(desk.verify(52000).await);
    fs::remove_file(folder.file("helper.ok")).unwrap();
    assert!(!desk.verify(52000).await);
    desk.advance(99.0);
    assert!(!desk.verify(52000).await);
    assert_eq!(lines(folder.file("helper.log")).len(), attempts + 2);
    desk.advance(1.0);
    assert!(!desk.verify(52000).await);
    assert_eq!(lines(folder.file("helper.log")).len(), attempts + 3, "成功一次之后从头计算");
}

/// 同一批里多出的应答说明管道已经错位，刚收到的结果也不可信。
#[tokio::test(flavor = "local")]
async fn a_surplus_answer_voids_the_result_received_with_it() {
    let folder = Folder::new();
    // 一次写出两行。`printf` 会逐行写出，读取的一方可能先看到第一行。
    let desk = Desk::new(folder.helper("cat <<'E'\n{\"verified\":true}\n{\"verified\":true}\nE"));
    assert!(!desk.verify(52000).await);
    assert!(!desk.verify(52000).await);

    // 稍后才多出来的应答不影响已经交付的结果，但这一代不再使用。
    let folder = Folder::new();
    let twice = r#"echo $$ > "$0.pid"; echo '{"verified":true}'; until [ -e "$0.go" ]; do sleep 0.01; done; echo '{"verified":true}'"#;
    let desk = Desk::new(folder.helper(twice));
    assert!(desk.verify(52000).await);
    let pid = Pid::from_raw(lines(folder.file("helper.pid"))[0].parse().unwrap()).unwrap();
    fs::write(folder.file("helper.go"), "").unwrap();
    gone(pid).await;
    assert!(!desk.verify(52000).await);
    fs::remove_file(folder.file("helper.go")).unwrap();
    desk.advance(100.0);
    assert!(desk.verify(52000).await);
}

#[tokio::test(flavor = "local")]
async fn answers_of_the_wrong_kind_end_the_generation() {
    for answer in [
        r#"{"process":"Demo"}"#,
        r#"{"verified":"true"}"#,
        r#"{"verified":true,"process":"Demo"}"#,
        "true",
        "null",
        "[]",
        "",
        "{",
    ] {
        let folder = Folder::new();
        let desk = Desk::new(folder.helper(&logging(&format!("echo '{answer}'"))));
        assert!(!desk.verify(52000).await, "{answer}");
        assert!(!desk.verify(52001).await, "{answer}");
        assert_eq!(lines(folder.file("helper.log")), ["52000"], "{answer}");
    }
    for answer in [
        r#"{"verified":true}"#,
        r#"{"process":7}"#,
        r#"{"process":null}"#,
        r#"{"bundle":["x"]}"#,
        r#"[{"process":"x"}]"#,
    ] {
        let folder = Folder::new();
        let desk = Desk::new(folder.helper(&logging(&format!("echo '{answer}'"))));
        assert_eq!(desk.identify().await, Owner::default(), "{answer}");
        assert!(!desk.verify(52001).await, "{answer}");
        assert_eq!(lines(folder.file("helper.log")), ["443"], "{answer}");
    }
}

#[tokio::test(flavor = "local")]
async fn owners_keep_only_typed_fields_and_unconfirmed_ones_only_their_status() {
    let text = |value: &str| Some(value.to_owned());
    let full = Owner {
        process: text("Browser"),
        bundle: text("org.example"),
        pid: Some(321),
        process_path: text("/Applications/Browser"),
        signing_id: text("org.example.signed"),
        parent_bundle: text("org.example.parent"),
        app_name: text("Browser"),
        origin_status: text("socket"),
    };
    let row = concat!(
        r#"{"process":"Browser","bundle":"org.example","pid":321,"processPath":"/Applications/Browser","#,
        r#""signingID":"org.example.signed","parentBundle":"org.example.parent","appName":"Browser","#,
        r#""originStatus":"socket","command":"--secret"}"#
    );
    let status = |status: &str| Owner { origin_status: text(status), ..Owner::default() };
    for (answer, expected) in [
        (row, full),
        ("{}", Owner::default()),
        (r#"{"process":"X","pid":"7","processPath":3,"appName":{}}"#, Owner { process: text("X"), ..Owner::default() }),
        (r#"{"process":"X","pid":9,"originStatus":"unknown"}"#, status("unknown")),
        (r#"{"process":"X","pid":9,"originStatus":"forwarder"}"#, status("forwarder")),
    ] {
        let folder = Folder::new();
        let desk = Desk::new(folder.helper(&format!("echo '{answer}'")));
        assert_eq!(desk.identify().await, expected, "{answer}");
    }
}

/// 助手只得到查询本身，不继承会话的环境变量。
#[tokio::test(flavor = "local")]
async fn the_helper_sees_queries_in_order_and_nothing_else() {
    let folder = Folder::new();
    let helper = folder.helper(
        r#"echo "$#|$PATH|${HOME-}|${CARGO_MANIFEST_DIR-}|$q" >> "$0.log"
        case "$q" in *verifyPID*) echo '{"verified":true}';; *) echo '{"process":"Demo"}';; esac"#,
    );
    let desk = Desk::new(helper);
    let (owner, verified, again) = tokio::join!(desk.identify(), desk.verify(52000), desk.identify());
    assert_eq!((owner.process.as_deref(), verified, again.process.as_deref()), (Some("Demo"), true, Some("Demo")));
    let identify = r#"{"srcIP":"fd00::2","srcPort":52000,"ip":"fd7a:7761:7461:7275::9","port":443,"openedAtMs":1234}"#;
    let verify =
        r#"{"verifyPID":800,"srcIP":"127.0.0.1","srcPort":12001,"ip":"127.0.0.1","port":52000,"openedAtMs":1111}"#;
    let expected = [identify, verify, identify].map(|query| format!("0|/usr/bin:/bin|||{query}"));
    assert_eq!(lines(folder.file("helper.log")), expected);
}

#[tokio::test(flavor = "local")]
async fn without_a_usable_helper_nothing_is_known() {
    let folder = Folder::new();
    for helper in [folder.file("missing"), "relative/helper".into(), folder.0.clone()] {
        let desk = Desk::new(helper);
        assert_eq!(desk.identify().await, Owner::default());
        assert!(!desk.verify(52000).await);
    }
    let none = Owners::new(None, Rc::new(|| 0.0));
    assert!(!none.verify(PROOF, 12001, 52000).await);
}

/// 助手即使不理会管道关闭，也随查询方一起结束。
#[tokio::test(flavor = "local")]
async fn the_helper_is_terminated_with_its_owner() {
    let folder = Folder::new();
    let helper = folder.helper(r#"echo $$ > "$0.pid"; echo '{"process":"Demo"}'; exec sleep 1000"#);
    let desk = Desk::new(helper);
    assert_eq!(desk.identify().await.process.as_deref(), Some("Demo"));
    let pid = lines(folder.file("helper.pid"))[0].parse().unwrap();
    let pid = Pid::from_raw(pid).unwrap();
    assert!(test_kill_process(pid).is_ok());
    drop(desk);
    gone(pid).await;
}
