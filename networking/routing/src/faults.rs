//! 选路自身的错误，以及哪些失败说明线路有问题。

use twinferry_base::{
    Fault,
    fault::{RESET, TIMED_OUT},
};
use twinferry_tunnel::open::stage;

pub const RULE: &str = "ERR_ROUTE_RULE";
pub const UNAVAILABLE: &str = "ERR_ROUTE_UNAVAILABLE";
pub const NETWORK_CHANGED: &str = "ERR_NETWORK_CHANGED";

/// 尚未开始连接出口。
pub const TRANSPORT: &str = "TRANSPORT";

/// 外层连接自身的故障。证书、凭据、目标和策略的错误不会因为换一条线路而改变，不在其中。
const LINK_FAILURES: [&str; 13] = [
    RESET,
    "ECONNREFUSED",
    "ECONNABORTED",
    "EPIPE",
    TIMED_OUT,
    "EHOSTUNREACH",
    "ENETDOWN",
    "ENETUNREACH",
    "ENOTFOUND",
    "EAI_AGAIN",
    "ERR_TLS_HANDSHAKE_TIMEOUT",
    "ERR_TUNNEL_CLOSED",
    UNAVAILABLE,
];

/// 建链期间线路已经变化。
pub fn outdated() -> Fault {
    Fault::new(UNAVAILABLE, "线路在交接前已变更").at(TRANSPORT)
}

pub fn network_changed() -> Fault {
    Fault::new(NETWORK_CHANGED, "网络环境已变更，请新建连接").at(TRANSPORT)
}

/// 失败发生在提交目标之前。此后的失败属于目标，不说明线路有问题。
pub fn is_before_target(fault: &Fault) -> bool {
    !matches!(fault.stage.as_deref(), Some(stage::OPEN | stage::DNS))
}

/// 线路故障。只有这类失败可以换线。
pub fn is_link_failure(fault: &Fault) -> bool {
    is_before_target(fault) && LINK_FAILURES.contains(&fault.code())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_connection_failures_before_the_target_blame_the_line() {
        for code in LINK_FAILURES {
            for (stage, blamed) in [
                (stage::CONNECT, true),
                (stage::AUTH, true),
                (TRANSPORT, true),
                (stage::OPEN, false),
                (stage::DNS, false),
            ] {
                assert_eq!(is_link_failure(&Fault::new(code, "x").at(stage)), blamed, "{code} {stage}");
            }
        }
        for code in [
            "CERT_HAS_EXPIRED",
            "DEPTH_ZERO_SELF_SIGNED_CERT",
            "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
            "ERR_TLS_CERT_ALTNAME_INVALID",
            "ERR_TUNNEL_CERTIFICATE",
            "ERR_TUNNEL_ALPN",
            "ERR_TUNNEL_AUTH",
            "ERR_TUNNEL_CAPABILITY",
            "ERR_TARGET",
            "ERR_TARGET_DNS",
            "ERR_TUN_DEVICE",
            "ERR_PACKET_PROTOCOL",
            "ERR_SELF",
            RULE,
            NETWORK_CHANGED,
            "EAI_FAIL",
            "EADDRNOTAVAIL",
            "ABORT_ERR",
            "",
        ] {
            assert!(!is_link_failure(&Fault::new(code, "x").at(stage::CONNECT)), "{code}");
        }
        assert!(!is_link_failure(&Fault::plain("没有错误码")));
    }
}
