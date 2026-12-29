//! 命令链接、版本切换与卸载。

use crate::support::{User, assemble, script};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

struct Links {
    commands: [PathBuf; 2],
    active: PathBuf,
}

impl Links {
    fn of(user: &User) -> Self {
        let local = user.home.join(".local");
        Self {
            commands: ["wataru", "wataru-server"].map(|name| local.join("bin").join(name)),
            active: local.join("opt/wataru-current"),
        }
    }

    fn targets(&self) -> [Option<PathBuf>; 3] {
        let [command, server] = &self.commands;
        [command, server, &self.active].map(|link| fs::read_link(link).ok())
    }
}

async fn from(user: &User, root: &Path, args: &[&str]) -> crate::support::Output {
    user.finish(user.command_from(root, args)).await
}

#[tokio::test]
async fn switching_versions_only_moves_one_link() {
    let user = User::configured(&[]).await;
    let links = Links::of(&user);
    let newer = user.directory.join("package B");
    assemble(&newer);
    let installed = user.manage(&["install"], 0).await;
    assert_eq!(installed, json!({ "installed": user.root, "bin": user.home.join(".local/bin") }));
    let expected = |root: &Path| {
        let command = |name: &str| Some(links.active.join("bin").join(name));
        [command("wataru"), command("wataru-server"), Some(root.to_owned())]
    };
    assert_eq!(links.targets(), expected(&user.root));
    // 经三级链接启动时仍以真实的软件包目录为准。
    let linked = user.home.join(".local");
    let output = user.finish({
        let mut command = tokio::process::Command::new(linked.join("bin/wataru"));
        command.arg("version").env("HOME", &user.home).env_remove("XDG_STATE_HOME").env_remove("XDG_CONFIG_HOME");
        command
    });
    assert_eq!(output.await.json()["wataru"], "1.2.3");
    let server = tokio::process::Command::new(linked.join("bin/wataru-server")).arg("--help").output().await.unwrap();
    assert!(server.status.success() && String::from_utf8(server.stdout).unwrap().contains("--allow-target"));

    user.manage(&["start"], 0).await;
    let refused = from(&user, &newer, &["install"]).await;
    assert_eq!(refused.reason(), "监管实例归属不符，请使用原程序和原状态目录停止服务");
    assert_eq!(from(&user, &newer, &["stop"]).await.reason(), refused.reason());
    user.stop().await;

    let switched = from(&user, &newer, &["install"]).await.json();
    assert_eq!((&switched["installed"], &switched["previous"]), (&json!(newer), &json!(user.root)));
    assert_eq!(links.targets(), expected(&newer));
    // 重复安装不改变结果。
    assert_eq!(from(&user, &newer, &["install"]).await.json()["previous"], json!(newer));
    assert_eq!(user.run(&["uninstall"]).await.reason(), "请用当前安装的版本卸载");
    user.manage(&["install"], 0).await;
    let config = fs::read(user.config_file()).unwrap();
    assert_eq!(user.manage(&["uninstall"], 0).await, json!({ "unlinked": user.root }));
    assert_eq!(links.targets(), [None, None, None]);
    assert!(user.root.join("bin/wataru").exists() && newer.exists());
    assert_eq!(fs::read(user.config_file()).unwrap(), config);
    let left: Vec<_> = fs::read_dir(user.home.join(".local/opt")).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test]
async fn an_older_release_can_be_replaced() {
    let user = User::new();
    let links = Links::of(&user);
    // 旧版本的管理命令是脚本，主体在 lib/cli.js。
    let older = user.directory.join("wataru-v1.0.0/wataru");
    fs::create_dir_all(older.join("bin")).unwrap();
    fs::create_dir_all(older.join("lib")).unwrap();
    script(&older.join("bin/wataru"), "exit 0\n");
    fs::write(older.join("lib/cli.js"), "").unwrap();
    fs::create_dir_all(links.active.parent().unwrap()).unwrap();
    fs::create_dir_all(links.commands[0].parent().unwrap()).unwrap();
    symlink(&older, &links.active).unwrap();
    symlink(links.active.join("bin/wataru"), &links.commands[0]).unwrap();
    assert_eq!(user.manage(&["install"], 0).await["previous"], json!(older));
    assert_eq!(links.targets()[2], Some(user.root.clone()));
    // 旧版本不认识这里的目录，要先撤下全部链接才能装回去。
    user.manage(&["uninstall"], 0).await;
    assert_eq!(links.targets(), [None, None, None]);
}

#[tokio::test]
async fn ownership_is_checked_against_the_literal_symlink_target() {
    let user = User::new();
    let links = Links::of(&user);
    user.manage(&["install"], 0).await;
    for link in &links.commands {
        let target = fs::read_link(link).unwrap();
        for suffix in ["/", "/."] {
            let mut foreign = target.clone().into_os_string();
            foreign.push(suffix);
            fs::remove_file(link).unwrap();
            symlink(&foreign, link).unwrap();
            assert!(!link.exists(), "目录后缀使普通命令无法执行");
            let message = format!("命令位置已被其他程序占用：{}", link.display());
            for action in ["install", "uninstall"] {
                assert_eq!(user.run(&[action]).await.reason(), message);
                assert_eq!(fs::read_link(link).unwrap().as_os_str(), foreign);
                assert_eq!(fs::read_link(&links.active).unwrap(), user.root);
            }
        }
        fs::remove_file(link).unwrap();
        symlink(target, link).unwrap();
    }

    let mut other = user.root.clone().into_os_string();
    other.push("/.");
    fs::remove_file(&links.active).unwrap();
    symlink(&other, &links.active).unwrap();
    assert_eq!(user.run(&["uninstall"]).await.reason(), "请用当前安装的版本卸载");
    assert_eq!(fs::read_link(&links.active).unwrap().as_os_str(), other);
    assert!(links.commands.iter().all(|link| link.is_symlink()));
}

#[tokio::test]
async fn an_unrelated_wataru_command_does_not_identify_a_package() {
    let user = User::new();
    let links = Links::of(&user);
    let bin = user.home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(links.active.parent().unwrap()).unwrap();
    symlink(&user.home, &links.active).unwrap();
    let refused = async || {
        let reason = format!("无法核对原安装，请检查 {}", links.active.display());
        assert_eq!(user.run(&["install"]).await.reason(), reason);
        assert_eq!(links.targets(), [None, None, Some(user.home.clone())]);
    };
    let command = bin.join("wataru");
    fs::create_dir(&command).unwrap();
    refused().await;
    fs::remove_dir(&command).unwrap();
    script(&command, "exit 0");
    refused().await;
    symlink("other", bin.join("wataru-server")).unwrap();
    refused().await;
}

#[tokio::test]
async fn foreign_files_are_never_replaced() {
    let user = User::new();
    let links = Links::of(&user);
    let [command, server] = &links.commands;
    fs::create_dir_all(command.parent().unwrap()).unwrap();
    fs::create_dir_all(links.active.parent().unwrap()).unwrap();
    let refused = async |reason: String| {
        let before = links.targets();
        for action in ["install", "uninstall"] {
            assert_eq!(user.run(&[action]).await.reason(), reason, "{action}");
        }
        assert_eq!(links.targets(), before);
    };
    fs::write(command, "自己的脚本").unwrap();
    refused(format!("不是 Wataru 管理的链接：{}", command.display())).await;
    assert_eq!(fs::read_to_string(command).unwrap(), "自己的脚本");
    fs::remove_file(command).unwrap();
    symlink("/usr/bin/true", server).unwrap();
    refused(format!("命令位置已被其他程序占用：{}", server.display())).await;
    fs::remove_file(server).unwrap();
    fs::create_dir(&links.active).unwrap();
    refused(format!("不是 Wataru 管理的链接：{}", links.active.display())).await;
    fs::remove_dir(&links.active).unwrap();

    for foreign in [user.directory.join("removed"), user.home.clone()] {
        symlink(&foreign, &links.active).unwrap();
        let reason = format!("无法核对原安装，请检查 {}", links.active.display());
        assert_eq!(user.run(&["install"]).await.reason(), reason);
        assert_eq!(links.targets(), [None, None, Some(foreign)]);
        fs::remove_file(&links.active).unwrap();
    }
    let report: Value = user.manage(&["install"], 0).await;
    assert_eq!(report.get("previous"), None);
}
