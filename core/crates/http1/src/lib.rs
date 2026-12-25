//! HTTP/1 报文头、分帧与正文编解码。纯内存状态机，不做 I/O。
//!
//! 请求和响应共用同一套严格语法。裸 LF、折行、重复或矛盾的分帧字段一律拒绝，不做修正：
//! 入口会重新生成报文头和分块边界，前后两跳只要对报文边界有不同理解，就可能把一条报文的正文
//! 当成下一条报文。
//!
//! 用法：`HeadReader` 取出报文头，按其中的 `Framing` 建一个 `BodyReader`，读到 `Body::End` 后再回到
//! `HeadReader`。转发时由 `request_out` 或 `response_out` 写报文头，用它们返回的 `BodyWriter` 写正文。
//! 输入缓冲由调用方持有，这里只取走属于当前报文的字节。

mod body;
mod forward;
mod head;
mod headers;
mod scan;

pub use body::{Body, BodyReader, BodyWriter};
pub use forward::{CONTINUE, ESTABLISHED, error_response, request_out, response_out};
pub use head::{Expect, Framing, HeadReader, RequestHead, ResponseHead, Version};
pub use headers::Headers;

use twinferry_base::Fault;

/// 错误码和原因沿用 llhttp 的名称，界面、事件和日志按它们识别。
fn invalid(code: &'static str, reason: &str) -> Fault {
    Fault::new(code, format!("Parse Error: {reason}"))
}

/// 对端在报文中途结束。
fn truncated() -> Fault {
    invalid("HPE_INVALID_EOF_STATE", "Invalid EOF state")
}
