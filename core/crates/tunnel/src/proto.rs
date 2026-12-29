//! 隧道协议的状态码与目标地址编码。

use bytes::{Bytes, BytesMut};
use std::{
    net::{Ipv4Addr, Ipv6Addr},
    time::Duration,
};
use wataru_base::{
    Fault, Result, Target,
    addr::{ipv6_text, is_ipv6},
    clock::{Tick, within},
};

/// 目标不可达时携带 RESULT 状态的错误码。
pub const TARGET: &str = "ERR_TARGET";
/// 出口不具备所请求能力。
pub const CAPABILITY: &str = "ERR_TUNNEL_CAPABILITY";

/// RESULT 状态码，与 SOCKS5 应答码取值相同。
pub mod status {
    pub const OK: u8 = 0;
    pub const GENERAL_FAILURE: u8 = 1;
    pub const NOT_ALLOWED: u8 = 2;
    pub const NETWORK_UNREACHABLE: u8 = 3;
    pub const HOST_UNREACHABLE: u8 = 4;
    pub const CONNECTION_REFUSED: u8 = 5;
    pub const TTL_EXPIRED: u8 = 6;
    pub const COMMAND_NOT_SUPPORTED: u8 = 7;
    pub const ADDRESS_TYPE_NOT_SUPPORTED: u8 = 8;

    pub fn label(code: u8) -> Option<&'static str> {
        const LABELS: [&str; 9] = [
            "成功",
            "常规失败",
            "规则不允许",
            "网络不可达",
            "主机不可达",
            "连接被拒绝",
            "TTL 超时",
            "命令不支持",
            "地址类型不支持",
        ];
        LABELS.get(usize::from(code)).copied()
    }
}

/// 连接目标的错误对应的 RESULT 状态。
pub fn connect_status(fault: &Fault) -> u8 {
    match fault.code() {
        "ECONNREFUSED" => status::CONNECTION_REFUSED,
        "ENETUNREACH" | "ENETDOWN" => status::NETWORK_UNREACHABLE,
        "EHOSTUNREACH" | "ENOTFOUND" | "EAI_AGAIN" | "EAI_FAIL" => status::HOST_UNREACHABLE,
        "ETIMEDOUT" => status::TTL_EXPIRED,
        _ => status::GENERAL_FAILURE,
    }
}

const IPV4: u8 = 1;
const DOMAIN: u8 = 3;
const IPV6: u8 = 4;

fn target_port(port: u16) -> Result<u16> {
    if port == 0 { Err(Fault::plain("目标端口为 0")) } else { Ok(port) }
}

/// OPEN 的地址部分，沿用 SOCKS5 编码，端口必须非零。
pub fn encode_target(target: &Target) -> Result<Vec<u8>> {
    let Target { host, port } = target;
    let port = target_port(*port)?;
    let mut bytes = Vec::with_capacity(host.len() + 4);
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        bytes.push(IPV4);
        bytes.extend(ip.octets());
    } else if is_ipv6(host) {
        // 带 zone 或内嵌点分 IPv4 的写法只在本机有意义，不能原样交给出口。
        let ip = host.parse::<Ipv6Addr>().ok().filter(|_| !host.contains('.'));
        let ip = ip.ok_or_else(|| Fault::plain(format!("无法编码的 IPv6 地址: {host}")))?;
        bytes.push(IPV6);
        bytes.extend(ip.octets());
    } else {
        let length = u8::try_from(host.len()).ok().filter(|length| *length > 0);
        bytes.extend([DOMAIN, length.ok_or_else(|| Fault::plain(format!("无法编码的目标域名: {host}")))?]);
        bytes.extend(host.as_bytes());
    }
    bytes.extend(port.to_be_bytes());
    Ok(bytes)
}

/// 可按字节数精确读取的一侧。取剩的字节留在原处，之后仍按序读到。
pub trait Exact: Sync {
    /// 读取下一段，至少一个、至多 `limit` 个字节。对端已经结束时为错误。
    fn read_some(&self, limit: usize) -> impl Future<Output = Result<Bytes>> + Send;

    /// 分帧通道中尚不能交付的最后一段到达时间。未分帧的通道每次收到数据即可交付。
    fn last_fragment(&self) -> Option<Tick> {
        None
    }

    fn read_exact(&self, count: usize) -> impl Future<Output = Result<Bytes>> + Send {
        async move {
            let first = self.read_some(count).await?;
            if first.len() == count {
                return Ok(first);
            }
            let mut joined = BytesMut::from(&first[..]);
            while joined.len() < count {
                joined.extend_from_slice(&self.read_some(count - joined.len()).await?);
            }
            Ok(joined.freeze())
        }
    }
}

/// 协商阶段的读取方。期限约束的是对端的沉默，每收到一段就重新计时，不限制协商的总时长。
pub struct Patient<'a, S> {
    pub source: &'a S,
    pub idle: Duration,
}

impl<S: Exact> Exact for Patient<'_, S> {
    async fn read_some(&self, limit: usize) -> Result<Bytes> {
        let mut reading = std::pin::pin!(self.source.read_some(limit));
        let mut left = self.idle;
        loop {
            if let Some(result) = within(left, reading.as_mut()).await {
                return result;
            }
            let Some(progress) = self.source.last_fragment() else { return Err(idle_fault(self.idle)) };
            left = self.idle.saturating_sub(progress.elapsed());
            if left.is_zero() {
                return Err(idle_fault(self.idle));
            }
        }
    }
}

/// 握手阶段的空闲期限到期。
pub fn idle_fault(limit: Duration) -> Fault {
    Fault::timed_out(format!("握手阶段空闲超时（{}ms）", limit.as_millis()))
}

/// 按类型字节读取地址部分，SOCKS5 请求与 OPEN 共用。未知类型返回 `None`，空域名返回空串。
pub async fn read_host(source: &impl Exact, kind: u8) -> Result<Option<String>> {
    Ok(Some(match kind {
        IPV4 => {
            let bytes = source.read_exact(4).await?;
            Ipv4Addr::from(<[u8; 4]>::try_from(&bytes[..]).expect("刚读取的 4 字节")).to_string()
        }
        IPV6 => {
            let bytes = source.read_exact(16).await?;
            ipv6_text(Ipv6Addr::from(<[u8; 16]>::try_from(&bytes[..]).expect("刚读取的 16 字节")))
        }
        DOMAIN => match source.read_exact(1).await?[0] {
            0 => String::new(),
            length => String::from_utf8_lossy(&source.read_exact(length.into()).await?).into_owned(),
        },
        _ => return Ok(None),
    }))
}

pub async fn read_port(source: &impl Exact) -> Result<u16> {
    Ok(u16::from_be_bytes(source.read_exact(2).await?[..].try_into().expect("刚读取的 2 字节")))
}

/// 读取 OPEN 携带的目标。
pub async fn read_target(source: &impl Exact) -> Result<Target> {
    let kind = source.read_exact(1).await?[0];
    let host = read_host(source, kind).await?;
    let host = host.ok_or_else(|| Fault::plain(format!("不支持的目标地址类型 0x{kind:x}")))?;
    if host.is_empty() {
        return Err(Fault::plain("目标域名为空"));
    }
    let port = target_port(read_port(source).await?)?;
    Ok(Target { host, port })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Input(Mutex<Bytes>);

    impl Exact for Input {
        async fn read_some(&self, limit: usize) -> Result<Bytes> {
            let mut left = self.0.lock().unwrap();
            let count = limit.min(left.len());
            if count == 0 { Err(Fault::plain("不足")) } else { Ok(left.split_to(count)) }
        }
    }

    fn encoded(host: &str, port: u16) -> Vec<u8> {
        encode_target(&Target::new(host, port)).unwrap()
    }

    #[tokio::test]
    async fn addresses_round_trip_in_socks5_form() {
        assert_eq!(encoded("127.0.0.1", 443), [1, 127, 0, 0, 1, 1, 187]);
        assert_eq!(encoded("example.test", 80), [&[3, 12][..], b"example.test", &[0, 80]].concat());
        assert_eq!(encoded("2001:db8::1", 1)[..5], [4, 0x20, 1, 0x0d, 0xb8]);
        for (host, port) in [("127.0.0.1", 1), ("2001:db8::1", 65535), ("例子.test", 443), (&"a".repeat(255), 2)] {
            let input = Input(Mutex::new(encoded(host, port).into()));
            assert_eq!(read_target(&input).await.unwrap(), Target::new(host, port));
            assert!(input.0.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn refuses_targets_the_exit_cannot_interpret() {
        for host in ["", "fe80::1%en0", "::ffff:192.0.2.1", &"a".repeat(256)] {
            assert!(encode_target(&Target::new(host, 80)).is_err(), "{host}");
        }
        assert!(encode_target(&Target::new("127.0.0.1", 0)).is_err());
    }

    /// 逐字节到达的慢速对端可以用完任意长的总时间，沉默则不能超过期限。
    #[tokio::test(start_paused = true)]
    async fn only_silence_is_bounded() {
        struct Slow(Input);
        impl Exact for Slow {
            async fn read_some(&self, _: usize) -> Result<Bytes> {
                tokio::time::sleep(Duration::from_secs(20)).await;
                match self.0.read_some(1).await {
                    Ok(byte) => Ok(byte),
                    Err(_) => std::future::pending().await,
                }
            }
        }
        let limit = Duration::from_secs(30);
        let mut bytes = encoded("slow.example.test", 443);
        let slow = Slow(Input(Mutex::new(bytes.clone().into())));
        let target = read_target(&Patient { source: &slow, idle: limit }).await.unwrap();
        assert_eq!(target, Target::new("slow.example.test", 443));
        bytes.pop();
        let slow = Slow(Input(Mutex::new(bytes.into())));
        let fault = read_target(&Patient { source: &slow, idle: limit }).await.unwrap_err();
        assert_eq!((fault.code(), fault.to_string()), ("ETIMEDOUT", "握手阶段空闲超时（30000ms）".into()));
    }

    #[tokio::test]
    async fn malformed_targets_are_rejected() {
        for (bytes, message) in [
            (vec![2, 0, 0], "不支持的目标地址类型 0x2"),
            (vec![3, 0, 0, 80], "目标域名为空"),
            (vec![1, 1, 1, 1, 1, 0, 0], "目标端口为 0"),
        ] {
            assert_eq!(read_target(&Input(Mutex::new(bytes.into()))).await.unwrap_err().to_string(), message);
        }
    }
}
