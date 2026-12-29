//! 随源码公开的测试身份，不能用于真实部署。

use std::{env, fs, path::PathBuf};
use wataru_base::config::Token;
use wataru_tls::{ClientTls, Trust};
use wataru_tunnel::open::Identity;

pub const TOKEN: &str = "_jgluoPAuWfa9knrocl1d8UL95tDSN4u25CmhQnCAzU";
pub const WRONG_TOKEN: &str = "vAwkIfGLPE5m-gMqq_u9WfgMFCTOGFtJdIqSGJfiNyg";
/// 夹具证书的服务器名称。
pub const NAME: &str = "localhost";

/// 网络实验从运行时的源码根目录取夹具，构建容器的路径不一定存在。
/// Cargo 的库测试和 macOS 的独立对端则从包目录或空目录启动，仍使用各自源码树的夹具。
pub fn path(name: &str) -> String {
    let mut directory = env::current_dir().expect("当前目录").join("core/test/fixtures");
    if !directory.is_dir() {
        directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../core/test/fixtures");
    }
    directory.join(name).into_os_string().into_string().expect("夹具路径是文本")
}

/// 直接使用隧道协议库时的客户端身份。
pub fn identity(token: &str) -> Identity {
    let ca = fs::read(path("tls-ca.pem")).expect("读取夹具证书");
    Identity {
        name: NAME.into(),
        tls: ClientTls::new(&Trust::from_pem(&ca)),
        token: Token::parse(token).expect("夹具凭据格式正确"),
    }
}
