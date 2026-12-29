//! 应用更新之后仍在运行的适配器。
//!
//! 适配器是旧程序，它原来的位置上已经是另一个版本。这里先让它应答一次，再替换磁盘上的文件，然后把标准
//! 输入输出原样接给它。

use std::{fs, os::unix::fs::PermissionsExt, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, copy, stdin, stdout},
    process::Command,
};

/// 以 `args` 启动 `kernel` 的一份副本，副本放在它旁边。
pub async fn run(kernel: &str, args: &[&str]) -> ! {
    let program = format!("{kernel}.{}", std::process::id());
    fs::copy(kernel, &program).expect("复制内核");
    let mut adapter = Command::new(&program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("启动内核");
    let mut input = adapter.stdin.take().expect("已接管标准输入");
    let mut output = BufReader::new(adapter.stdout.take().expect("已接管标准输出"));
    input.write_all(b"{\"requestID\":\"ready\",\"action\":\"runtime\"}\n").await.expect("询问版本");
    let mut reply = String::new();
    output.read_line(&mut reply).await.expect("版本应答");
    assert!(reply.contains("\"succeeded\""), "{reply}");

    let next = format!("{program}.next");
    fs::write(&next, "#!/bin/sh\necho 0.0.1\n").expect("写出另一个版本");
    fs::set_permissions(&next, fs::Permissions::from_mode(0o755)).expect("写出另一个版本");
    fs::rename(&next, &program).expect("替换内核");
    tokio::spawn(async move { copy(&mut stdin(), &mut input).await });
    let mut console = stdout();
    copy(&mut output, &mut console).await.expect("转交应答");
    console.flush().await.expect("转交应答");
    let status = adapter.wait().await.expect("等待内核");
    fs::remove_file(&program).expect("删除副本");
    std::process::exit(status.code().unwrap_or(1))
}
