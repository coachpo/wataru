//! 报文头和分块尾部共用的增量扫描。

use crate::{headers::Headers, invalid};
use bytes::{Buf, Bytes, BytesMut};
use std::ops::Range;
use twinferry_base::{Fault, Result};

/// 有上限时，原始字节也不能超过此值。`limit` 不计空白、分隔符和换行，单靠它挡不住一直发送空白的对端。
const RAW_LIMIT: usize = 64 * 1024;

/// 从报文头或尾部的首字节开始的扫描进度。
///
/// 只记录位置，收全之前不取走输入。每个字节只检查一次，工作量与输入成正比；
/// 判定只取决于字节内容，与分几次到达无关。
#[derive(Default)]
pub struct Scan {
    limit: Option<usize>,
    counted: usize,
    /// 下一个待检查的字节。
    pub pos: usize,
    /// 当前地址、状态短语、字段名或字段值的起点。
    pub mark: usize,
    step: Step,
    name: Range<usize>,
    fields: Vec<(Range<usize>, Range<usize>)>,
}

#[derive(Clone, Copy, Default)]
enum Step {
    /// 行首，可能是字段名，也可能是结尾的空行。
    #[default]
    Line,
    Name,
    /// 冒号之后、值之前的空白。
    Blank,
    Value,
    /// 字段行的 LF。
    LineFeed,
    /// 空行的 LF。
    End,
}

impl Scan {
    pub fn new(limit: Option<usize>) -> Self {
        Self { limit, ..Self::default() }
    }

    /// 本轮可以检查的输入。不越过原始字节上限，否则超限和语法错误谁先报出会随到达方式变化。
    pub fn window<'a>(&self, input: &'a [u8]) -> &'a [u8] {
        match self.limit {
            Some(_) => &input[..input.len().min(RAW_LIMIT)],
            None => input,
        }
    }

    /// `window` 已经看完仍未收全：等待更多输入，或者已经超限。
    pub fn wait(&self, window: &[u8]) -> Result<()> {
        if self.limit.is_some() && window.len() == RAW_LIMIT { Err(overflow()) } else { Ok(()) }
    }

    /// 越过属于 `class` 的字节，返回其后的第一个字节；输入用完时为 `None`。
    pub fn skip(&mut self, input: &[u8], class: impl Fn(u8) -> bool) -> Option<u8> {
        self.pos += input[self.pos..].iter().take_while(|byte| class(**byte)).count();
        input.get(self.pos).copied()
    }

    /// 同 `skip`，越过的字节计入上限。
    pub fn take(&mut self, input: &[u8], class: impl Fn(u8) -> bool) -> Result<Option<u8>> {
        let start = self.pos;
        let next = self.skip(input, class);
        self.counted += self.pos - start;
        if self.limit.is_some_and(|limit| self.counted >= limit) { Err(overflow()) } else { Ok(next) }
    }

    /// 扫描字段行直到空行。返回 `true` 时 `pos` 指向空行之后。
    pub fn fields(&mut self, input: &[u8]) -> Result<bool> {
        while let Some(&byte) = input.get(self.pos) {
            match self.step {
                Step::Line if byte == b'\r' => self.advance(Step::End),
                Step::Line => self.begin(Step::Name),
                Step::Name => match self.take(input, is_token)? {
                    Some(b':') if self.pos > self.mark => {
                        self.name = self.mark..self.pos;
                        self.advance(Step::Blank);
                    }
                    Some(_) => return Err(invalid("HPE_INVALID_HEADER_TOKEN", "Invalid header token")),
                    None => {}
                },
                Step::Blank if is_blank(byte) => self.pos += 1,
                Step::Blank => self.begin(Step::Value),
                Step::Value => match self.take(input, is_text)? {
                    Some(b'\r') => {
                        let blank = input[self.mark..self.pos].iter().rev().take_while(|byte| is_blank(**byte)).count();
                        self.fields.push((self.name.clone(), self.mark..self.pos - blank));
                        self.advance(Step::LineFeed);
                    }
                    Some(b'\n') => return Err(invalid("HPE_CR_EXPECTED", "Missing expected CR after header value")),
                    Some(_) => return Err(invalid("HPE_INVALID_HEADER_TOKEN", "Invalid header value char")),
                    None => {}
                },
                Step::LineFeed if byte == b'\n' => self.advance(Step::Line),
                Step::LineFeed => return Err(invalid("HPE_LF_EXPECTED", "Missing expected LF after header value")),
                Step::End if byte == b'\n' => {
                    self.pos += 1;
                    return Ok(true);
                }
                Step::End => return Err(invalid("HPE_STRICT", "Expected LF after headers")),
            }
        }
        Ok(false)
    }

    /// 从 `input` 取走已经收全的部分，并为下一段复位。
    pub fn finish(&mut self, input: &mut BytesMut) -> Headers {
        let scan = std::mem::replace(self, Self::new(self.limit));
        // 复制一份。报文头要保留到响应结束，不能因此占住大得多的读取缓冲。
        let block = Bytes::copy_from_slice(&input[..scan.pos]);
        input.advance(scan.pos);
        Headers(scan.fields.into_iter().map(|(name, value)| (block.slice(name), block.slice(value))).collect())
    }

    fn advance(&mut self, step: Step) {
        self.pos += 1;
        self.step = step;
    }

    fn begin(&mut self, step: Step) {
        self.mark = self.pos;
        self.step = step;
    }
}

fn overflow() -> Fault {
    invalid("HPE_HEADER_OVERFLOW", "Header overflow")
}

/// 匹配定长文本，`#` 代表一位数字。已有字节对不上时返回其位置，还没收全时返回 `false`。
pub fn fits(pattern: &[u8], text: &[u8]) -> Result<bool, usize> {
    let matches = |(want, byte): (&u8, &u8)| if *want == b'#' { byte.is_ascii_digit() } else { want == byte };
    match pattern.iter().zip(text).position(|pair| !matches(pair)) {
        Some(at) => Err(at),
        None => Ok(text.len() >= pattern.len()),
    }
}

/// 行尾必须是 CRLF。返回 `false` 表示还没收全。
pub fn line_end(text: &[u8]) -> Result<bool> {
    fits(b"\r\n", text).map_err(|_| match text[0] {
        b'\n' => invalid("HPE_CR_EXPECTED", "Missing expected CR before LF"),
        _ => invalid("HPE_STRICT", "Expected LF after CR"),
    })
}

/// RFC 9110 的 token 字符。
pub fn is_token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

/// 字段值和块扩展引号内允许的字符：TAB、可见 ASCII、空格和 0x80 以上的字节。
pub fn is_text(byte: u8) -> bool {
    matches!(byte, b'\t' | b' '..=b'~' | 0x80..)
}

/// RFC 3986 的 authority 字符，含百分号、端口和用户信息的分隔符。
pub fn is_authority(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@%[]".contains(&byte)
}

fn is_blank(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t')
}
