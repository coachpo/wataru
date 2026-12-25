//! 随源码公开的测试身份，不能用于真实部署。

use std::fs;
use twinferry_base::config::Token;
use twinferry_tls::{ClientTls, Trust};
use twinferry_tunnel::open::Identity;

const DIRECTORY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../core/test/fixtures");
pub const TOKEN: &str = "_jgluoPAuWfa9knrocl1d8UL95tDSN4u25CmhQnCAzU";
pub const WRONG_TOKEN: &str = "vAwkIfGLPE5m-gMqq_u9WfgMFCTOGFtJdIqSGJfiNyg";
/// 夹具证书的服务器名称。
pub const NAME: &str = "localhost";

pub fn path(name: &str) -> String {
    format!("{DIRECTORY}/{name}")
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
