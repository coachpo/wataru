//! `setup` 的命令行。严格解析：任何不认识或有歧义的写法都拒绝，不能让用户以为设置已经生效。

use crate::settings::{Kind, Settings, kind};
use twinferry_base::{Fault, Result};

/// 一次 `setup` 给出的选项。
#[derive(Debug, Default, PartialEq)]
pub struct Edits {
    /// 同名配置项的新取值，都是命令行上的原文；重复给出时以最后一次为准。
    pub values: Settings,
    /// 解除已保存的目标限制。
    pub unrestricted: bool,
    pub new_identity: bool,
}

/// 支持 `--名称 取值`、`--名称=取值`、`--开关` 和 `--no-开关`。
pub fn parse(args: Vec<String>) -> Result<Edits> {
    let mut edits = Edits::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg.as_str(), None),
        };
        let unknown = || Fault::plain(format!("未知参数 {flag}"));
        let name = flag.strip_prefix("--").ok_or_else(unknown)?;
        if matches!(kind(name), Some(Kind::Text | Kind::Number)) {
            let value = match inline {
                Some(value) => value.to_owned(),
                None => args.next().ok_or_else(|| Fault::plain(format!("参数 {flag} 缺少取值")))?,
            };
            // 多半是漏写了取值，后面跟着的是下一个选项。
            if inline.is_none() && value.len() > 1 && value.starts_with('-') {
                return Err(Fault::plain(format!("参数 {flag} 缺少取值；取值以 - 开头时请写成 {flag}=取值")));
            }
            edits.values.set(name, value);
            continue;
        }
        let (name, on) = name.strip_prefix("no-").map_or((name, true), |name| (name, false));
        match name {
            "unrestricted" => edits.unrestricted = on,
            "new-identity" => edits.new_identity = on,
            name if kind(name) == Some(Kind::Switch) => edits.values.set(name, on),
            _ => return Err(unknown()),
        }
        if inline.is_some() {
            return Err(Fault::plain(format!("参数 {flag} 不接受取值")));
        }
    }
    Ok(edits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parsed(args: &[&str]) -> Result<Edits> {
        parse(args.iter().map(|arg| (*arg).to_owned()).collect())
    }

    #[test]
    fn values_keep_their_text_and_the_last_one_wins() {
        let edits = parsed(&["--no-uu", "--uu", "--port=1", "--name=a=b", "--port", "002", "--no-tun"]).unwrap();
        let mut expected = Settings::default();
        for (key, value) in [("uu", json!(true)), ("port", json!("002")), ("name", json!("a=b")), ("tun", json!(false))]
        {
            expected.set(key, value);
        }
        assert_eq!(edits, Edits { values: expected, ..Edits::default() });
        let edits = parsed(&["--host=-", "--allow-target=", "--mtu=-5", "--identity", "", "--dns-ttl", "-"]).unwrap();
        assert_eq!(
            [edits.values.text("host"), edits.values.text("mtu"), edits.values.text("dns-ttl")],
            ["-", "-5", "-"]
        );
        assert!(edits.values.contains("allow-target") && edits.values.contains("identity"));
        let edits = parsed(&["--new-identity", "--unrestricted", "--no-new-identity"]).unwrap();
        assert!(edits.unrestricted && !edits.new_identity);
    }

    #[test]
    fn anything_ambiguous_is_rejected_without_echoing_values() {
        for (args, expected) in [
            (&["--foo=secret"][..], "未知参数 --foo"),
            (&["foo"], "未知参数 foo"),
            (&["-p", "1"], "未知参数 -p"),
            (&["--"], "未知参数 --"),
            (&["--uu", "x"], "未知参数 x"),
            (&["--no-name"], "未知参数 --no-name"),
            (&["--no-port", "1"], "未知参数 --no-port"),
            (&["--no-no-uu"], "未知参数 --no-no-uu"),
            (&["--port"], "参数 --port 缺少取值"),
            (&["--port", "--udp"], "参数 --port 缺少取值；取值以 - 开头时请写成 --port=取值"),
            (&["--uu=1"], "参数 --uu 不接受取值"),
            (&["--no-uu=1"], "参数 --no-uu 不接受取值"),
        ] {
            assert_eq!(parsed(args).unwrap_err().to_string(), expected, "{args:?}");
        }
    }
}
