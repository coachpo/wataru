//! 握手错误的归类。
//!
//! 只有真正的断线和超时才能用线路故障码，它们会触发自动换线。证书、协议与应用协议不符时换一条
//! 线路也不会成功，还会掩盖配置错误或中间人。

use crate::trust::UNTRUSTED;
use rustls::{AlertDescription, CertificateError, Error, InvalidMessage, PeerIncompatible, PeerMisbehaved};
use std::io::{self, ErrorKind};
use twinferry_base::{Fault, Result, fault::RESET};

/// 接入的连接没有按时完成 TLS 握手。
pub const HANDSHAKE_TIMED_OUT: &str = "ERR_TLS_HANDSHAKE_TIMEOUT";
/// 对端没有协商出所需的应用协议。
pub const ALPN: &str = "ERR_TUNNEL_ALPN";
/// 对端不是 TLS 服务，或发来的不是 TLS 记录。
pub const NOT_TLS: &str = "ERR_SSL_WRONG_VERSION_NUMBER";

pub fn closed() -> Fault {
    Fault::new(RESET, "TLS 握手完成前连接已关闭")
}

pub fn no_server_protocol() -> Fault {
    Fault::new(ALPN, "隧道服务器未协商所需应用协议")
}

pub fn no_client_protocol() -> Fault {
    Fault::new(ALPN, "客户端未协商所需应用协议")
}

/// 把握手返回的错误还原为带稳定错误码的 [`Fault`]。
pub fn handshake(error: io::Error) -> Fault {
    let Some(tls) = error.get_ref().and_then(|inner| inner.downcast_ref::<Error>()) else {
        return match error.kind() {
            ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe => closed(),
            _ => error.into(),
        };
    };
    let code = match tls {
        Error::InvalidCertificate(CertificateError::Other(other)) if other.0.is::<Fault>() => {
            return other.0.downcast_ref::<Fault>().expect("刚核对的类型").clone();
        }
        // 证书本身的问题都带着错误码传出，这里只剩握手签名。
        Error::InvalidCertificate(_) => return Fault::new(UNTRUSTED, "服务器不能证明持有证书的私钥"),
        Error::NoCertificatesPresented => UNTRUSTED,
        Error::NoApplicationProtocol => return no_client_protocol(),
        Error::AlertReceived(AlertDescription::NoApplicationProtocol)
        | Error::PeerMisbehaved(PeerMisbehaved::SelectedUnofferedApplicationProtocol) => return no_server_protocol(),
        Error::AlertReceived(AlertDescription::CloseNotify) => return closed(),
        Error::AlertReceived(alert) => alert_code(*alert),
        Error::InvalidMessage(InvalidMessage::InvalidContentType | InvalidMessage::UnknownProtocolVersion) => NOT_TLS,
        Error::PeerIncompatible(
            PeerIncompatible::ServerTlsVersionIsDisabledByOurConfig
            | PeerIncompatible::ServerDoesNotSupportTls12Or13
            | PeerIncompatible::Tls12NotOfferedOrEnabled
            | PeerIncompatible::SupportedVersionsExtensionRequired,
        ) => "ERR_SSL_UNSUPPORTED_PROTOCOL",
        _ => "ERR_SSL_PROTOCOL_ERROR",
    };
    Fault::new(code, format!("TLS 握手失败: {tls}"))
}

/// 已建立的连接上一次读取的结果。对端只关闭 TCP 而没有发 `close_notify` 同样算结束，得到 0：
/// 内容是否完整由上层的分帧判断。
pub fn received(result: io::Result<usize>) -> Result<usize> {
    let error = match result {
        Ok(count) => return Ok(count),
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(0),
        Err(error) => error,
    };
    let Some(tls) = error.get_ref().and_then(|inner| inner.downcast_ref::<Error>()) else { return Err(error.into()) };
    let code = match tls {
        // TLS 1.3 的客户端先完成握手，才会收到服务端对客户端证书的拒绝。
        Error::AlertReceived(alert) => alert_code(*alert),
        Error::DecryptError => "ERR_SSL_DECRYPTION_FAILED_OR_BAD_RECORD_MAC",
        Error::InvalidMessage(InvalidMessage::InvalidContentType | InvalidMessage::UnknownProtocolVersion) => {
            "ERR_SSL_BAD_RECORD_TYPE"
        }
        _ => "ERR_SSL_PROTOCOL_ERROR",
    };
    Err(Fault::new(code, format!("TLS 连接出错: {tls}")))
}

/// 对端告警的 OpenSSL 名称。
fn alert_code(alert: AlertDescription) -> &'static str {
    match alert {
        AlertDescription::UnexpectedMessage => "ERR_SSL_SSL/TLS_ALERT_UNEXPECTED_MESSAGE",
        AlertDescription::BadRecordMac => "ERR_SSL_SSL/TLS_ALERT_BAD_RECORD_MAC",
        AlertDescription::DecryptionFailed => "ERR_SSL_TLSV1_ALERT_DECRYPTION_FAILED",
        AlertDescription::RecordOverflow => "ERR_SSL_TLSV1_ALERT_RECORD_OVERFLOW",
        AlertDescription::DecompressionFailure => "ERR_SSL_SSL/TLS_ALERT_DECOMPRESSION_FAILURE",
        AlertDescription::HandshakeFailure => "ERR_SSL_SSL/TLS_ALERT_HANDSHAKE_FAILURE",
        AlertDescription::NoCertificate => "ERR_SSL_SSL/TLS_ALERT_NO_CERTIFICATE",
        AlertDescription::BadCertificate => "ERR_SSL_SSL/TLS_ALERT_BAD_CERTIFICATE",
        AlertDescription::UnsupportedCertificate => "ERR_SSL_SSL/TLS_ALERT_UNSUPPORTED_CERTIFICATE",
        AlertDescription::CertificateRevoked => "ERR_SSL_SSL/TLS_ALERT_CERTIFICATE_REVOKED",
        AlertDescription::CertificateExpired => "ERR_SSL_SSL/TLS_ALERT_CERTIFICATE_EXPIRED",
        AlertDescription::CertificateUnknown => "ERR_SSL_SSL/TLS_ALERT_CERTIFICATE_UNKNOWN",
        AlertDescription::IllegalParameter => "ERR_SSL_SSL/TLS_ALERT_ILLEGAL_PARAMETER",
        AlertDescription::UnknownCA => "ERR_SSL_TLSV1_ALERT_UNKNOWN_CA",
        AlertDescription::AccessDenied => "ERR_SSL_TLSV1_ALERT_ACCESS_DENIED",
        AlertDescription::DecodeError => "ERR_SSL_TLSV1_ALERT_DECODE_ERROR",
        AlertDescription::DecryptError => "ERR_SSL_TLSV1_ALERT_DECRYPT_ERROR",
        AlertDescription::ExportRestriction => "ERR_SSL_TLSV1_ALERT_EXPORT_RESTRICTION",
        AlertDescription::ProtocolVersion => "ERR_SSL_TLSV1_ALERT_PROTOCOL_VERSION",
        AlertDescription::InsufficientSecurity => "ERR_SSL_TLSV1_ALERT_INSUFFICIENT_SECURITY",
        AlertDescription::InternalError => "ERR_SSL_TLSV1_ALERT_INTERNAL_ERROR",
        AlertDescription::InappropriateFallback => "ERR_SSL_TLSV1_ALERT_INAPPROPRIATE_FALLBACK",
        AlertDescription::UserCanceled => "ERR_SSL_TLSV1_ALERT_USER_CANCELLED",
        AlertDescription::NoRenegotiation => "ERR_SSL_TLSV1_ALERT_NO_RENEGOTIATION",
        AlertDescription::MissingExtension => "ERR_SSL_TLSV13_ALERT_MISSING_EXTENSION",
        AlertDescription::UnsupportedExtension => "ERR_SSL_TLSV1_UNSUPPORTED_EXTENSION",
        AlertDescription::CertificateUnobtainable => "ERR_SSL_TLSV1_CERTIFICATE_UNOBTAINABLE",
        AlertDescription::UnrecognisedName => "ERR_SSL_TLSV1_UNRECOGNIZED_NAME",
        AlertDescription::BadCertificateStatusResponse => "ERR_SSL_TLSV1_BAD_CERTIFICATE_STATUS_RESPONSE",
        AlertDescription::BadCertificateHashValue => "ERR_SSL_TLSV1_BAD_CERTIFICATE_HASH_VALUE",
        AlertDescription::UnknownPSKIdentity => "ERR_SSL_TLSV1_ALERT_UNKNOWN_PSK_IDENTITY",
        AlertDescription::CertificateRequired => "ERR_SSL_TLSV13_ALERT_CERTIFICATE_REQUIRED",
        _ => "ERR_SSL_PROTOCOL_ERROR",
    }
}
