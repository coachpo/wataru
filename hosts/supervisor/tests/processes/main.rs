//! 用真实进程检查监管者。
//!
//! 本程序就是被监管的可执行文件：由测试派生时按第一个参数扮演监管者、入口替身或线路组件替身，
//! 命令行与正式程序相同；直接运行时执行下面列出的用例。

mod daemon;
mod desktop;
mod fake;
mod routes;
mod support;
mod switching;

use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    env,
    io::Write,
    path::PathBuf,
    pin::Pin,
    process::exit,
    sync::{Mutex, mpsc},
    thread,
    time::Duration,
};
use wataru_supervisor::Kernel;

/// 只有测试派生的进程才按参数切换角色。
const ROLES: &str = "WATARU_TEST_ROLES";
/// 多数用例在等待进程启动和退避，可以并行。
const THREADS: usize = 4;
/// 单个用例的期限，按真实时间计算：有的用例会暂停 tokio 的时钟。
const LIMIT: Duration = Duration::from_secs(60);

type Test = (&'static str, fn() -> Pin<Box<dyn Future<Output = ()>>>);

macro_rules! tests {
    ($($module:ident: $($(#[$meta:meta])? $name:ident)*;)*) => {
        const TESTS: &[Test] = &[$($(
            $(#[$meta])?
            (concat!(stringify!($module), "::", stringify!($name)), || Box::pin($module::$name())),
        )*)*];
    };
}

tests! {
    daemon:
        failed_starts_are_reported_and_leave_only_the_log
        background_roles_recover_with_the_same_supervisor
        a_busy_port_is_retried_and_reported_until_it_is_free
        arguments_after_the_separator_belong_to_the_role
        a_reused_pid_is_neither_trusted_nor_stopped
        a_removed_working_directory_does_not_hide_a_live_instance
        recovery_does_not_depend_on_inherited_signal_settings
        a_stuck_role_is_killed_before_the_stop_is_answered
        a_start_is_withdrawn_when_its_launcher_leaves
        interrupted_detach_waits_for_the_supervisor_to_exit
        a_start_that_never_listens_is_given_up
        signals_are_forwarded_and_the_exit_code_is_kept
        invalid_commands_fail_before_touching_an_instance
        idle_control_connections_block_nobody
        a_stalled_log_reader_is_told_what_it_missed;
    desktop:
        a_long_state_path_can_be_taken_over
        a_cleaner_excludes_new_instances_until_it_ends
        #[cfg(target_os = "linux")]
        a_record_is_only_visible_while_its_channel_exists
        a_live_instance_survives_the_cleanup_of_another_roles_record
        a_reused_pid_that_answers_again_is_not_cleared
        records_sharing_a_socket_are_cleared_one_at_a_time
        a_record_rewritten_during_cleanup_is_kept
        losing_the_launcher_during_the_first_query_cancels_the_start
        instances_are_independent_and_requests_name_their_generation
        a_late_stop_cannot_reach_the_next_generation
        a_failed_first_listen_keeps_its_code_and_is_not_retried
        a_start_is_refused_before_anything_is_created
        a_cancelled_or_abandoned_start_leaves_nothing
        cancellation_wins_over_a_buffered_launch_reply
        failed_cleanup_overrides_cancellation_and_timeout
        a_dead_supervisors_buffered_reply_cannot_confirm_start_or_cancellation
        a_frozen_supervisor_cannot_block_cancellation
        a_lost_worker_or_a_wrong_claim_is_never_published
        a_worker_lost_after_the_claim_is_reported_as_unknown
        a_supervisor_killed_during_the_handoff_is_reported_as_unknown
        a_start_that_never_completes_times_out
        #[cfg(target_os = "linux")]
        an_undelivered_result_stops_the_instance
        leaving_a_probe_withdraws_only_that_probe
        requests_waiting_for_a_lost_worker_are_answered
        a_probe_in_flight_is_answered_when_the_instance_stops
        a_missing_sample_does_not_hide_the_instance
        a_command_line_instance_refuses_desktop_requests
        a_desktop_instance_answers_the_command_line
        an_unrecognized_reply_is_not_an_absent_instance
        malformed_control_requests_change_nothing
        an_exit_is_supervised_apart_from_the_entry
        a_caller_that_stops_reading_cannot_hold_the_supervisor
        an_instance_outlives_the_console_that_started_it
        a_stuck_worker_is_killed_before_the_stop_is_answered;
    routes:
        a_managed_worker_learns_its_routes_first
        a_start_must_name_the_selected_route
        direct_profiles_start_their_routes_only_for_a_probe
        the_bridge_identity_lives_as_long_as_its_supervisor
        the_selected_session_is_reported_apart_from_outside_addresses
        mapping_diagnostics_reach_the_console_without_private_text
        outer_failures_are_attributed_once_per_item
        a_sample_handled_after_the_worker_exited_is_not_a_success
        workers_and_components_are_replaced_independently
        a_killed_supervisor_leaves_no_process_behind
        a_stuck_component_delays_the_stop_answer
        a_start_that_fails_takes_its_components_down
        network_actions_reach_this_and_the_next_generation;
    switching:
        a_switch_keeps_the_worker_and_is_kept_by_the_next_one
        a_local_start_runs_no_component_until_an_exit_is_chosen
        former_components_stay_until_their_connections_end
        a_refused_switch_changes_nothing
        the_latest_of_several_switches_wins
        a_caller_that_leaves_withdraws_its_switch
        a_worker_lost_while_committing_restarts_with_the_old_configuration
        requests_for_another_generation_are_refused
        a_uu_login_in_use_needs_a_restart
        a_line_is_checked_without_being_chosen
        only_the_costs_are_compared;
}

/// 归属标识用的内核目录。它不必存在。
fn kernel() -> Kernel {
    Kernel {
        program: env::current_exe().unwrap(),
        directory: PathBuf::from("/nonexistent/Wataru.app/内核 core"),
        identity,
    }
}

/// 桥身份的替身，每次生成不同的内容。
fn identity() -> Value {
    let id = uuid::Uuid::new_v4().to_string();
    json!({"key": format!("PRIVATE KEY {id}"), "cert": "pem", "certificate": format!("certificate {id}"), "token": id})
}

fn main() {
    wataru_process::enter();
    let args: Vec<String> = env::args().skip(1).collect();
    if env::var_os(ROLES).is_none() {
        // SAFETY: 此时还没有启动其他线程。
        unsafe { env::set_var(ROLES, "1") };
        run(&args);
    }
    let rest = args[1..].to_vec();
    match args[0].as_str() {
        "client" | "server" => fake::worker(&rest),
        "supervise" => wataru_supervisor::hosted(kernel()),
        "daemon" => wataru_supervisor::main(kernel(), rest),
        "cloudflared-guard" => wataru_transports::cloudflare::guard(rest),
        "uu-helper" => fake::uu_helper(&rest),
        "hold-cleanup" => fake::hold_cleanup(&rest),
        "console" => fake::console(&rest),
        "flood-log" => fake::flood_log(&rest),
        role => panic!("未知角色 {role}"),
    }
}

/// 依次执行名称含有任一参数的用例，没有参数时执行全部。
fn run(args: &[String]) -> ! {
    let filters: Vec<_> = args.iter().filter(|arg| !arg.starts_with('-')).collect();
    let selected: VecDeque<_> = TESTS
        .iter()
        .filter(|(name, _)| filters.is_empty() || filters.iter().any(|filter| name.contains(filter.as_str())))
        .collect();
    let total = selected.len();
    let queue = Mutex::new(selected);
    let failed = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                loop {
                    let Some((name, test)) = queue.lock().unwrap().pop_front() else { return };
                    let passed = perform(name, *test);
                    println!("test {name} ... {}", if passed { "ok" } else { "FAILED" });
                    if !passed {
                        failed.lock().unwrap().push(name);
                    }
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    println!("\ntest result: {} passed; {} failed {failed:?}", total - failed.len(), failed.len());
    std::io::stdout().flush().unwrap();
    exit(i32::from(!failed.is_empty()));
}

fn perform(name: &str, test: fn() -> Pin<Box<dyn Future<Output = ()>>>) -> bool {
    let (done, finished) = mpsc::channel::<()>();
    let body = move || {
        let _done = done;
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(test());
    };
    let thread = thread::Builder::new().name(name.to_owned()).spawn(body).unwrap();
    // 线程结束时发送端随之丢弃，无论成功还是 panic。
    if finished.recv_timeout(LIMIT) == Err(mpsc::RecvTimeoutError::Timeout) {
        println!("用例超时，文件留在 {:?} 供检查", support::reclaim(name));
        return false;
    }
    thread.join().is_ok()
}
