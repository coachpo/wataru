//! 管理命令的初始状态。此后创建的文件和派生的进程都以它为准。

use crate::package::{Environment, Package};
use rustix::{fs::Mode, process::umask};
use std::{collections::BTreeMap, env, ffi::OsString, os::unix::process::CommandExt, process};
use wataru_base::{Fault, Result};
use wataru_process::raise_file_limit;

/// 固定权限掩码和环境变量。
///
/// 用户 shell 里可能有凭据、代理和加载器设置。环境不同时，以同一进程号重新执行自己：清理过的环境
/// 不会经 `/proc` 露出它们，也不影响本进程加载的库。
pub fn enter(args: &[String]) -> Result<Package> {
    umask(Mode::RWXG | Mode::RWXO);
    let environment = Environment::inherited()?;
    let wanted: BTreeMap<OsString, OsString> =
        environment.variables().into_iter().map(|(name, value)| (name.into(), value.into())).collect();
    if env::vars_os().collect::<BTreeMap<_, _>>() != wanted {
        let program = env::current_exe()?;
        let error = process::Command::new(&program).args(args).env_clear().envs(wanted).exec();
        return Err(Fault::syscall("exec", &error, program.display()));
    }
    raise_file_limit();
    Package::current(environment)
}
