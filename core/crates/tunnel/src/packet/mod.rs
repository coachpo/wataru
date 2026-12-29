//! 数据报协议 `wataru/packet-1`：能力探测、UDP 与原始 IP。
//!
//! OPEN 声明用途，RESULT 总是附带出口能力。之后的 DATA 流由 `长度(2) 报文` 组成。

mod framer;
mod session;
pub mod udp;

use crate::proto::{CAPABILITY, Exact, TARGET, encode_target, read_target, status};
pub use framer::{Framer, payload_length, payloads};
use serde::Serialize;
pub use session::{relay, relay_device};
use wataru_base::{Fault, Result, Target};

pub const DEFAULT_MTU: u16 = 1280;
const MAX_MTU: u16 = 9000;

/// 报文违反协议。
pub const PROTOCOL: &str = "ERR_PACKET_PROTOCOL";
/// 出口虚拟接口不可用。
pub const TUN_DEVICE: &str = "ERR_TUN_DEVICE";
/// 出口无法解析 UDP 目标。
pub const TARGET_DNS: &str = "ERR_TARGET_DNS";

/// 只在数据报协议中使用的 RESULT 状态。
pub const TUN_FAILURE: u8 = 9;
pub const DNS_FAILURE: u8 = 10;

const PROBE: u8 = 0;
const UDP: u8 = 1;
const IP: u8 = 2;

pub fn valid_mtu(mtu: u64) -> bool {
    (u64::from(DEFAULT_MTU)..=u64::from(MAX_MTU)).contains(&mtu)
}

fn protocol(message: impl Into<wataru_base::fault::Text>) -> Fault {
    Fault::new(PROTOCOL, message)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Probe,
    Udp(Target),
    Ip { mtu: u16 },
}

impl Request {
    pub fn encode(&self) -> Result<Vec<u8>> {
        Ok(match self {
            Self::Probe => vec![PROBE, 0, 0],
            Self::Udp(target) => [&[UDP, 0, 0][..], &encode_target(target)?].concat(),
            Self::Ip { mtu } if valid_mtu((*mtu).into()) => [&[IP][..], &mtu.to_be_bytes()].concat(),
            Self::Ip { .. } => return Err(protocol("IP 隧道 MTU 必须为 1280 至 9000")),
        })
    }

    pub async fn read(source: &impl Exact) -> Result<Self> {
        let header = source.read_exact(3).await?;
        let mtu = u16::from_be_bytes([header[1], header[2]]);
        match (header[0], mtu) {
            (IP, mtu) if valid_mtu(mtu.into()) => Ok(Self::Ip { mtu }),
            (UDP, 0) => Ok(Self::Udp(read_target(source).await?)),
            (PROBE, 0) => Ok(Self::Probe),
            _ => Err(protocol("不支持的数据报请求或 MTU")),
        }
    }

    fn granted(&self, capabilities: Capabilities) -> bool {
        match self {
            Self::Probe => true,
            Self::Udp(_) => capabilities.udp,
            Self::Ip { .. } => capabilities.ip,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    pub udp: bool,
    pub ip: bool,
}

/// 出口对请求的答复。未启用 IP 时 MTU 为 0。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    pub capabilities: Capabilities,
    pub mtu: u16,
}

impl Grant {
    pub fn encode(self, status: u8) -> [u8; 4] {
        let Capabilities { udp, ip } = self.capabilities;
        let [high, low] = if ip { self.mtu.to_be_bytes() } else { [0, 0] };
        [status, (u8::from(udp) * UDP) | (u8::from(ip) * IP), high, low]
    }

    /// 能力与 MTU 自相矛盾、超出请求，或业务请求没有对应能力，都按协议错误处理。
    pub fn decode([code, mask, high, low]: [u8; 4], request: &Request) -> Result<Self> {
        let mtu = u16::from_be_bytes([high, low]);
        let capabilities = Capabilities { udp: mask & UDP != 0, ip: mask & IP != 0 };
        let consistent = if capabilities.ip { valid_mtu(mtu.into()) } else { mtu == 0 };
        if mask & !(UDP | IP) != 0 || !consistent {
            return Err(protocol("出口返回了非法能力或 MTU"));
        }
        match code {
            status::OK => {}
            status::COMMAND_NOT_SUPPORTED => {
                let feature = match request {
                    Request::Probe => "能力探测",
                    Request::Udp(_) => "UDP",
                    Request::Ip { .. } => "IP 隧道",
                };
                return Err(Fault::new(CAPABILITY, format!("该出口未启用{feature}")));
            }
            TUN_FAILURE => {
                return Err(Fault::new(TUN_DEVICE, "出口虚拟接口未就绪，请检查占用、权限及双栈转发设置"));
            }
            DNS_FAILURE => return Err(Fault::new(TARGET_DNS, "出口无法解析 UDP 目标")),
            _ => {
                let label = status::label(code).ok_or_else(|| protocol("未知数据报应答"))?;
                return Err(Fault::new(TARGET, format!("数据报目标连接失败：{label}")).with_status(code));
            }
        }
        let oversized = matches!(request, Request::Ip { mtu: requested } if mtu > *requested);
        if !request.granted(capabilities) || oversized {
            return Err(protocol("出口应答与请求不匹配"));
        }
        Ok(Self { capabilities, mtu })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOTH: Capabilities = Capabilities { udp: true, ip: true };

    #[test]
    fn requests_have_a_fixed_wire_form() {
        assert_eq!(Request::Probe.encode().unwrap(), [0, 0, 0]);
        assert_eq!(Request::Ip { mtu: 1280 }.encode().unwrap(), [2, 5, 0]);
        let udp = Request::Udp(Target::new("127.0.0.1", 53));
        assert_eq!(udp.encode().unwrap(), [1, 0, 0, 1, 127, 0, 0, 1, 0, 53]);
        assert!(Request::Udp(Target::new("127.0.0.1", 0)).encode().is_err());
        for mtu in [0, 1279, 9001] {
            assert_eq!(Request::Ip { mtu }.encode().unwrap_err().code(), PROTOCOL);
        }
    }

    #[test]
    fn results_round_trip_and_hide_the_mtu_without_ip() {
        let grant = Grant { capabilities: BOTH, mtu: 1400 };
        assert_eq!(grant.encode(0), [0, 3, 5, 0x78]);
        assert_eq!(Grant::decode(grant.encode(0), &Request::Ip { mtu: 1400 }), Ok(grant));
        let udp = Grant { capabilities: Capabilities { udp: true, ip: false }, mtu: 1280 };
        assert_eq!(udp.encode(7), [7, 1, 0, 0]);
    }

    #[test]
    fn inconsistent_answers_are_protocol_errors() {
        let udp = Request::Udp(Target::new("a.test", 1));
        let ip = Request::Ip { mtu: 1400 };
        for (bytes, request, code) in [
            ([0, 4, 0, 0], &Request::Probe, PROTOCOL),
            ([0, 0, 5, 0], &Request::Probe, PROTOCOL),
            ([0, 2, 0, 0], &Request::Probe, PROTOCOL),
            ([0, 2, 0x23, 0x29], &Request::Probe, PROTOCOL),
            ([0, 0, 0, 0], &udp, PROTOCOL),
            ([0, 1, 0, 0], &ip, PROTOCOL),
            ([0, 2, 5, 0x79], &ip, PROTOCOL),
            ([200, 1, 0, 0], &udp, PROTOCOL),
            // 能力字段先于状态检查。
            ([7, 4, 0, 0], &udp, PROTOCOL),
            ([7, 1, 0, 0], &udp, CAPABILITY),
            ([TUN_FAILURE, 2, 5, 0], &ip, TUN_DEVICE),
            ([DNS_FAILURE, 1, 0, 0], &udp, TARGET_DNS),
            ([5, 1, 0, 0], &udp, TARGET),
        ] {
            assert_eq!(Grant::decode(bytes, request).unwrap_err().code(), code, "{bytes:?}");
        }
        assert_eq!(Grant::decode([5, 1, 0, 0], &udp).unwrap_err().status, Some(5));
    }
}
