//! 软件包与当前用户的目录，以及各组件能看到的环境变量。

use serde::Serialize;
use std::{
    env, fmt,
    path::{Component, Path, PathBuf},
};
use tokio::process::Command;
use wataru_base::{Fault, Result};

/// 只使用系统目录中的程序，不沿用用户 shell 的查找路径。
const PATH: &str = "/usr/bin:/bin";

/// 受监管的组件，按启动和输出的次序排列。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Server,
    Uu,
    Cloudflare,
}

impl Role {
    pub const ALL: [Self; 3] = [Self::Server, Self::Uu, Self::Cloudflare];

    pub fn name(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Uu => "uu",
            Self::Cloudflare => "cloudflare",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|role| role.name() == name)
    }

    /// 命令所指的组件，没有指定时为全部。
    pub fn selected(role: Option<Self>) -> impl Iterator<Item = Self> {
        Self::ALL.into_iter().filter(move |candidate| role.is_none_or(|role| role == *candidate))
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// 从调用者环境中保留的设置。
#[derive(Clone, Debug)]
pub struct Environment {
    pub home: String,
    pub lang: String,
    pub term: String,
    pub config_home: String,
    pub state_home: String,
}

impl Environment {
    /// 空值与未设置相同。无法表示的目录不能回退到另一份配置或另一实例。
    pub fn inherited() -> Result<Self> {
        let home = env::var("HOME").map_err(|_| Fault::plain("需要设置 HOME"))?;
        let xdg = |name: &str, default: &str| match env::var(name) {
            Ok(path) if !path.is_empty() => Ok(path),
            Ok(_) | Err(env::VarError::NotPresent) => Ok(format!("{home}/{default}")),
            Err(env::VarError::NotUnicode(_)) => Err(Fault::plain(format!("{name} 必须是 UTF-8 路径"))),
        };
        let pick = |name: &str, default: &str| {
            env::var(name).ok().filter(|value| !value.is_empty()).unwrap_or_else(|| default.to_owned())
        };
        Ok(Self {
            lang: pick("LANG", "C.UTF-8"),
            term: pick("TERM", "dumb"),
            config_home: xdg("XDG_CONFIG_HOME", ".config")?,
            state_home: xdg("XDG_STATE_HOME", ".local/state")?,
            home,
        })
    }

    /// 管理命令和监管者自己的全部环境变量。
    pub fn variables(&self) -> [(&'static str, &str); 6] {
        [
            ("HOME", &self.home),
            ("PATH", PATH),
            ("LANG", &self.lang),
            ("TERM", &self.term),
            ("XDG_CONFIG_HOME", &self.config_home),
            ("XDG_STATE_HOME", &self.state_home),
        ]
    }
}

/// 本软件包与当前用户的目录。
///
/// 控制请求逐字比较其中的路径来核对归属，命令链接也逐字比较目标，因此都折叠成同一种写法。
#[derive(Clone, Debug)]
pub struct Package {
    /// 软件包根目录，已解析全部符号链接。
    pub root: PathBuf,
    pub config_dir: PathBuf,
    pub state: PathBuf,
    /// 命令链接和版本指针所在的目录。
    pub local: PathBuf,
    environment: Environment,
}

impl Package {
    pub fn new(root: PathBuf, environment: Environment) -> Self {
        let inside = |home: &str, name: &str| normalize(&Path::new(home).join(name));
        Self {
            root,
            config_dir: inside(&environment.config_home, "wataru"),
            state: inside(&environment.state_home, "wataru"),
            local: inside(&environment.home, ".local"),
            environment,
        }
    }

    /// 由正在运行的 `bin/wataru` 确定。
    pub fn current(environment: Environment) -> Result<Self> {
        let program = env::current_exe()?;
        let root = program.ancestors().nth(2).filter(|root| root.to_str().is_some());
        Ok(Self::new(root.ok_or_else(|| Fault::plain("无法确定软件包目录"))?.to_owned(), environment))
    }

    pub fn bin(&self, name: &str) -> PathBuf {
        self.root.join("bin").join(name)
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.json")
    }

    pub fn pid_file(&self) -> PathBuf {
        self.state.join("manager.pid")
    }

    pub fn log(&self, role: Role) -> PathBuf {
        self.state.join(format!("{role}.log"))
    }

    /// 连接器独占的 HOME，它不会读到用户自己的 cloudflared 配置和登录状态。
    pub fn connector_home(&self) -> PathBuf {
        self.state.join("cloudflare")
    }

    /// 以该角色的环境运行 `bin` 中的程序。变量逐项列出：凭据、代理和加载器设置都不得进入组件。
    pub fn command(&self, role: Role, program: &str) -> Command {
        let Environment { home, lang, term, state_home, .. } = &self.environment;
        let mut command = Command::new(self.bin(program));
        command.env_clear().envs([("PATH", PATH), ("LANG", lang)]);
        match role {
            Role::Server => command.env("WATARU_SUPERVISED", "1"),
            Role::Uu => command.envs([("TERM", term), ("HOME", home), ("XDG_STATE_HOME", state_home)]),
            Role::Cloudflare => command.env("HOME", self.connector_home()),
        };
        command
    }
}

/// 折叠绝对路径中的 `.`、`..` 和多余的斜杠。不解析符号链接，路径也不必存在。
pub fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => _ = result.pop(),
            part => result.push(part),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_folded_without_touching_the_file_system() {
        for (path, expected) in [
            ("/a/b/../c//d/.", "/a/c/d"),
            ("/../../a", "/a"),
            ("/a/", "/a"),
            ("/a/no such/../link", "/a/link"),
            ("/~/x", "/~/x"),
            ("/", "/"),
        ] {
            assert_eq!(normalize(Path::new(path)).to_str(), Some(expected), "{path}");
        }
    }

    #[test]
    fn equivalent_homes_name_the_same_instance() {
        let environment = |home: &str| Environment {
            home: home.into(),
            lang: "C.UTF-8".into(),
            term: "dumb".into(),
            config_home: format!("{home}/.config"),
            state_home: format!("{home}/x/../.local/state"),
        };
        let [plain, untidy] = ["/home/u", "/home/u/"].map(|home| Package::new("/opt/t".into(), environment(home)));
        assert_eq!(plain.pid_file().to_str(), Some("/home/u/.local/state/wataru/manager.pid"));
        for path in [Package::pid_file, Package::config_file, |package: &Package| package.local.clone()] {
            assert_eq!(path(&plain).to_str(), path(&untidy).to_str());
        }
    }
}
