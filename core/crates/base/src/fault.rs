//! 跨模块、跨进程使用的错误。
//!
//! `code` 是对外契约：选路、SOCKS 应答、规则下载重试和桌面界面都按它的确切文本分支，
//! 不能随底层库改名。没有 `code` 的错误只表示一般失败，不得被当成线路故障。

use std::{borrow::Cow, error::Error, fmt, io, ops::Deref};

pub type Text = Cow<'static, str>;
pub type Result<T, E = Fault> = std::result::Result<T, E>;

/// 调用期限到。
pub const TIMED_OUT: &str = "ETIMEDOUT";
/// 调用方主动取消。
pub const ABORTED: &str = "ABORT_ERR";
/// 连接在完成前被对端关闭或复位。
pub const RESET: &str = "ECONNRESET";

#[derive(Clone, PartialEq, Eq)]
pub struct Fault(Box<Detail>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Detail {
    pub code: Option<Text>,
    pub message: Text,
    /// 失败所处的建链阶段，例如 `TCP/TLS`、`AUTH`、`OPEN/RESULT`、`DNS`。
    pub stage: Option<Text>,
    /// 出口返回的 RESULT 字节。
    pub status: Option<u8>,
    /// 桌面表单中应当定位的字段。
    pub field: Option<Text>,
    pub capability: Option<Text>,
    pub route_id: Option<String>,
    /// 操作可能已经生效，调用方必须先核对状态，不能直接重试。
    pub unknown: bool,
}

impl Fault {
    pub fn new(code: impl Into<Text>, message: impl Into<Text>) -> Self {
        let mut fault = Self::plain(message);
        fault.0.code = Some(code.into());
        fault
    }

    /// 没有错误码的一般失败。
    pub fn plain(message: impl Into<Text>) -> Self {
        Self(Box::new(Detail {
            code: None,
            message: message.into(),
            stage: None,
            status: None,
            field: None,
            capability: None,
            route_id: None,
            unknown: false,
        }))
    }

    pub fn timed_out(message: impl Into<Text>) -> Self {
        Self::new(TIMED_OUT, message)
    }

    pub fn aborted(message: impl Into<Text>) -> Self {
        Self::new(ABORTED, message)
    }

    /// 错误码；没有时返回空串，便于直接匹配。
    pub fn code(&self) -> &str {
        self.0.code.as_deref().unwrap_or_default()
    }

    pub fn is(&self, code: &str) -> bool {
        self.0.code.as_deref() == Some(code)
    }

    /// 仅在尚未标注阶段时写入。内层最先标注的阶段最准确，外层不得覆盖。
    pub fn at(mut self, stage: impl Into<Text>) -> Self {
        self.0.stage.get_or_insert_with(|| stage.into());
        self
    }

    pub fn with_stage(mut self, stage: impl Into<Text>) -> Self {
        self.0.stage = Some(stage.into());
        self
    }

    pub fn with_status(mut self, status: u8) -> Self {
        self.0.status = Some(status);
        self
    }

    pub fn with_field(mut self, field: impl Into<Text>) -> Self {
        self.0.field = Some(field.into());
        self
    }

    pub fn with_capability(mut self, capability: impl Into<Text>) -> Self {
        self.0.capability = Some(capability.into());
        self
    }

    pub fn with_route(mut self, route_id: impl Into<String>) -> Self {
        self.0.route_id = Some(route_id.into());
        self
    }

    pub fn with_message(mut self, message: impl Into<Text>) -> Self {
        self.0.message = message.into();
        self
    }

    pub fn or_code(mut self, code: impl Into<Text>) -> Self {
        self.0.code.get_or_insert_with(|| code.into());
        self
    }

    pub fn unknown(mut self) -> Self {
        self.0.unknown = true;
        self
    }

    /// 系统调用失败，文本沿用 `connect ECONNREFUSED 127.0.0.1:1` 的写法。
    pub fn syscall(name: &str, error: &io::Error, detail: impl fmt::Display) -> Self {
        let detail = detail.to_string();
        let space = if detail.is_empty() { "" } else { " " };
        match io_code(error) {
            Some(code) => Self::new(code, format!("{name} {code}{space}{detail}")),
            None => Self::plain(format!("{name} {error}{space}{detail}")),
        }
    }
}

impl Deref for Fault {
    type Target = Detail;

    fn deref(&self) -> &Detail {
        &self.0
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl fmt::Debug for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl Error for Fault {}

impl From<io::Error> for Fault {
    fn from(error: io::Error) -> Self {
        // 自定义错误可能一路经 io::Error 传递；还原原值，不能丢掉已经确定的错误码。
        if let Some(fault) = error.get_ref().and_then(|inner| inner.downcast_ref::<Fault>()) {
            return fault.clone();
        }
        match io_code(&error) {
            Some(code) => Self::new(code, code),
            None => Self::plain(error.to_string()),
        }
    }
}

impl From<Fault> for io::Error {
    fn from(fault: Fault) -> Self {
        io::Error::other(fault)
    }
}

fn io_code(error: &io::Error) -> Option<&'static str> {
    if let Some(errno) = error.raw_os_error() {
        return errno_name(errno);
    }
    Some(match error.kind() {
        io::ErrorKind::ConnectionReset => RESET,
        io::ErrorKind::ConnectionAborted => "ECONNABORTED",
        io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
        io::ErrorKind::BrokenPipe | io::ErrorKind::WriteZero => "EPIPE",
        io::ErrorKind::TimedOut => TIMED_OUT,
        io::ErrorKind::NotConnected => "ENOTCONN",
        _ => return None,
    })
}

macro_rules! errno_names {
    ($($name:ident)*) => {
        /// 系统错误号的符号名。
        pub fn errno_name(errno: i32) -> Option<&'static str> {
            // macOS 在对端复位与写入竞争时返回 EPROTOTYPE，含义就是连接已被复位。
            if errno == libc::EPROTOTYPE && cfg!(target_os = "macos") {
                return Some(RESET);
            }
            $(if errno == libc::$name { return Some(stringify!($name)); })*
            None
        }
    };
}

errno_names! {
    EPERM ENOENT ESRCH EINTR EIO ENXIO E2BIG ENOEXEC EBADF ECHILD EAGAIN ENOMEM EACCES EFAULT EBUSY
    EEXIST EXDEV ENODEV ENOTDIR EISDIR EINVAL ENFILE EMFILE ENOTTY ETXTBSY EFBIG ENOSPC ESPIPE EROFS
    EMLINK EPIPE ERANGE ENAMETOOLONG ENOTEMPTY ELOOP EPROTO ENOTSOCK EDESTADDRREQ EMSGSIZE EPROTOTYPE
    ENOPROTOOPT EPROTONOSUPPORT ENOTSUP EAFNOSUPPORT EADDRINUSE EADDRNOTAVAIL ENETDOWN ENETUNREACH
    ENETRESET ECONNABORTED ECONNRESET ENOBUFS EISCONN ENOTCONN ETIMEDOUT ECONNREFUSED EHOSTDOWN
    EHOSTUNREACH EALREADY EINPROGRESS ECANCELED
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_first_stage_and_restores_faults_through_io_errors() {
        let fault = Fault::timed_out("到期").at("DNS").at("TCP/TLS").with_status(6);
        assert_eq!(fault.stage.as_deref(), Some("DNS"));
        let restored = Fault::from(io::Error::from(fault.clone()));
        assert_eq!(restored, fault);
    }

    #[test]
    fn names_system_errors_like_the_wire_contract() {
        let refused = io::Error::from_raw_os_error(libc::ECONNREFUSED);
        let fault = Fault::syscall("connect", &refused, "127.0.0.1:1");
        assert_eq!(fault.code(), "ECONNREFUSED");
        assert_eq!(fault.to_string(), "connect ECONNREFUSED 127.0.0.1:1");
        assert_eq!(Fault::from(io::Error::from(io::ErrorKind::UnexpectedEof)).code(), "");
    }
}
