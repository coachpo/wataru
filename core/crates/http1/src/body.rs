//! 正文的增量解码与编码。

use crate::{
    head::Framing,
    headers::{Headers, write_fields},
    invalid,
    scan::{Scan, is_text, is_token, line_end},
    truncated,
};
use bytes::{Buf, Bytes, BytesMut};
use std::fmt::{self, Write};
use twinferry_base::Result;

/// 单个块的扩展名和值的总长上限。扩展不转发，也不占内存，超出只说明对端异常。
const EXTENSION_LIMIT: usize = 16 * 1024;

/// 正文的一段，或正文的结束。
#[derive(Clone, PartialEq, Eq)]
pub enum Body {
    /// 去掉分帧之后的正文，不为空。块边界不保留。
    Data(Bytes),
    /// 报文到此完整，携带尾部。
    End(Headers),
}

/// 只显示正文长度。
impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Data(data) => write!(f, "Data({} 字节)", data.len()),
            Self::End(trailers) => f.debug_tuple("End").field(trailers).finish(),
        }
    }
}

/// 一份正文的解码进度。
pub struct BodyReader {
    limit: Option<usize>,
    state: State,
}

enum State {
    Length(u64),
    Close,
    Size(SizeLine),
    /// 当前块剩余的数据。为 0 时还差数据之后的 CRLF。
    Chunk(u64),
    Trailers(Scan),
    Done,
}

impl BodyReader {
    /// `limit` 限制尾部，算法与 `HeadReader::new` 相同。
    pub fn new(framing: Framing, limit: Option<usize>) -> Self {
        let state = match framing {
            Framing::None | Framing::Length(0) => State::Done,
            Framing::Length(length) => State::Length(length),
            Framing::Chunked => State::Size(SizeLine::default()),
            Framing::Close => State::Close,
        };
        Self { limit, state }
    }

    /// 取出下一段正文，`None` 表示还需要输入。正文与 `input` 共用内存，不复制。
    ///
    /// 得到 `End` 之后，`input` 中剩下的字节不属于这份报文；再次调用仍是 `End`，不会取走它们。
    pub fn next(&mut self, input: &mut BytesMut) -> Result<Option<Body>> {
        loop {
            match &mut self.state {
                State::Done => return Ok(Some(Body::End(Headers::default()))),
                State::Close if input.is_empty() => return Ok(None),
                State::Close => return Ok(Some(Body::Data(input.split().freeze()))),
                State::Length(left) => {
                    let data = split(input, left);
                    if *left == 0 {
                        self.state = State::Done;
                    }
                    return Ok(data);
                }
                State::Size(line) => {
                    let Some(size) = line.read(input)? else { return Ok(None) };
                    self.state = if size == 0 { State::Trailers(Scan::new(self.limit)) } else { State::Chunk(size) };
                }
                State::Chunk(0) => {
                    if !line_end(input)? {
                        return Ok(None);
                    }
                    input.advance(2);
                    self.state = State::Size(SizeLine::default());
                }
                State::Chunk(left) => return Ok(split(input, left)),
                State::Trailers(scan) => {
                    let window = scan.window(input);
                    if !scan.fields(window)? {
                        scan.wait(window)?;
                        return Ok(None);
                    }
                    let trailers = scan.finish(input);
                    check_trailers(&trailers)?;
                    self.state = State::Done;
                    return Ok(Some(Body::End(trailers)));
                }
            }
        }
    }

    /// 对端不再发送。先用 `next` 取完 `input`，再调用本方法：靠关闭定界的正文到此完整，其余说明被截断。
    pub fn finish(&mut self) -> Result<Body> {
        match self.state {
            State::Close | State::Done => {
                self.state = State::Done;
                Ok(Body::End(Headers::default()))
            }
            _ => Err(truncated()),
        }
    }
}

/// 从 `input` 取出至多 `left` 字节。
fn split(input: &mut BytesMut, left: &mut u64) -> Option<Body> {
    if input.is_empty() {
        return None;
    }
    let size = usize::try_from(*left).map_or(input.len(), |left| left.min(input.len()));
    *left -= size as u64;
    Some(Body::Data(input.split_to(size).freeze()))
}

/// 尾部不能再声明分帧，否则会被不区分尾部的接收方当成报文头。
fn check_trailers(trailers: &Headers) -> Result<()> {
    if trailers.get("content-length").is_some() {
        let reason = "Content-Length can't be present with Transfer-Encoding";
        return Err(invalid("HPE_INVALID_CONTENT_LENGTH", reason));
    }
    if trailers.get("transfer-encoding").is_some() {
        return Err(invalid("HPE_INVALID_TRANSFER_ENCODING", "Invalid `Transfer-Encoding` header value"));
    }
    Ok(())
}

/// 块大小行的解析进度。扩展只检查语法和长度，内容丢弃。
#[derive(Default)]
struct SizeLine {
    size: u64,
    extension: usize,
    part: Part,
}

#[derive(Clone, Copy, Default)]
enum Part {
    /// 还没有任何数字。
    #[default]
    Start,
    Digits,
    /// 分号之后，扩展名之前。
    Extension,
    Name,
    Value,
    Quoted,
    /// 引号内反斜杠之后。
    Escaped,
    QuotedEnd,
    LineFeed,
}

impl SizeLine {
    /// 读到行尾时返回块大小。边读边取走，行再长也不占内存。
    fn read(&mut self, input: &mut BytesMut) -> Result<Option<u64>> {
        for (index, byte) in input.iter().enumerate() {
            if self.push(*byte)? {
                input.advance(index + 1);
                return Ok(Some(self.size));
            }
        }
        input.clear();
        Ok(None)
    }

    /// 处理一个字节，返回这一行是否结束。
    ///
    /// 数字后的空白、扩展里的裸 LF 都拒绝：有的实现会在那里结束块大小行，由此读出不同的块边界。
    fn push(&mut self, byte: u8) -> Result<bool> {
        use Part::*;
        self.part = match (self.part, byte) {
            (Start | Digits, _) if byte.is_ascii_hexdigit() => {
                let digit = (byte as char).to_digit(16).expect("已检查为十六进制数字");
                let size = self.size.checked_mul(16).map(|size| size | u64::from(digit));
                self.size = size.ok_or_else(|| invalid("HPE_INVALID_CHUNK_SIZE", "Chunk size overflow"))?;
                Digits
            }
            (Digits | Extension | Name | Value | QuotedEnd, b';') => Extension,
            (Digits | Name | Value | QuotedEnd, b'\r') => LineFeed,
            (Digits | Extension | Name | Value | QuotedEnd, b'\n') => {
                return Err(invalid("HPE_CR_EXPECTED", "Missing expected CR after chunk size"));
            }
            (Start | Digits, _) => return Err(invalid("HPE_INVALID_CHUNK_SIZE", "Invalid character in chunk size")),
            (Extension | Name, b'=') => Value,
            (Extension | Name, _) if is_token(byte) => self.count(Name)?,
            (Value, _) if is_token(byte) => self.count(Value)?,
            (Value, b'"') => self.count(Quoted)?,
            (Quoted, b'"') => self.count(QuotedEnd)?,
            (Quoted, b'\\') => self.count(Escaped)?,
            (Quoted | Escaped, _) if is_text(byte) => self.count(Quoted)?,
            (LineFeed, b'\n') => return Ok(true),
            (LineFeed, _) => return Err(invalid("HPE_STRICT", "Expected LF after chunk size")),
            _ => return Err(invalid("HPE_STRICT", "Invalid character in chunk extensions")),
        };
        Ok(false)
    }

    /// 把当前字节计入扩展长度，再转到 `next`。
    fn count(&mut self, next: Part) -> Result<Part> {
        self.extension += 1;
        if self.extension > EXTENSION_LIMIT {
            return Err(invalid("HPE_CHUNK_EXTENSIONS_OVERFLOW", "Chunk extensions overflow"));
        }
        Ok(next)
    }
}

/// 正文的写法，由 `request_out` 或 `response_out` 随报文头一起决定。
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyWriter {
    pub(crate) chunked: bool,
}

impl BodyWriter {
    /// 写出一段正文。每次调用形成一个块，调用方收到多少就写多少，不要攒够再发。
    pub fn data(&self, data: &[u8], out: &mut BytesMut) {
        if data.is_empty() {
            // 空块表示正文结束。
            return;
        }
        if self.chunked {
            write!(out, "{:x}\r\n", data.len()).expect("内存写入不会失败");
        }
        out.extend_from_slice(data);
        if self.chunked {
            out.extend_from_slice(b"\r\n");
        }
    }

    /// 结束正文。只有分块写法能携带尾部，其余情况下尾部被丢弃。
    pub fn end(&self, trailers: &Headers, out: &mut BytesMut) {
        if self.chunked {
            out.extend_from_slice(b"0\r\n");
            write_fields(trailers.iter(), out);
            out.extend_from_slice(b"\r\n");
        }
    }
}
