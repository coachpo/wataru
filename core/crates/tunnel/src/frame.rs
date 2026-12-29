//! 隧道分帧：`类型(1) 长度(2) 载荷`。
//!
//! DATA 承载应用字节，END 单向结束，心跳双向独立。取消帧只属于数据报协议：外层端口映射
//! 不一定传播 FIN，出口要靠它及时释放 UDP 与 TUN。

use wataru_base::{Fault, Result};

pub const HEADER: usize = 3;
/// 接收时允许的最大载荷。
pub const MAX_PAYLOAD: usize = 16 * 1024;
/// 发送时的最大载荷：连同帧头恰好装满一条 TLS 记录，不多出只有几个字节的尾记录。
pub const SEND_PAYLOAD: usize = MAX_PAYLOAD - HEADER;

const DATA: u8 = 0;
const END: u8 = 1;
const HEARTBEAT: u8 = 2;
const CANCEL: u8 = 3;

pub const END_FRAME: [u8; HEADER] = [END, 0, 0];
pub const HEARTBEAT_FRAME: [u8; HEADER] = [HEARTBEAT, 0, 0];
pub const CANCEL_FRAME: [u8; HEADER] = [CANCEL, 0, 0];

/// 对端用取消帧结束了会话。
pub const CANCELLED: &str = "ERR_PACKET_CANCELLED";

pub fn data_header(length: usize) -> [u8; HEADER] {
    debug_assert!(length <= MAX_PAYLOAD);
    let [high, low] = (length as u16).to_be_bytes();
    [DATA, high, low]
}

/// 增量解码。输入可以任意切分。
pub struct Decoder {
    cancellable: bool,
    header: [u8; HEADER],
    filled: usize,
    /// 当前 DATA 帧尚未到达的载荷。
    left: usize,
    ended: bool,
}

impl Decoder {
    pub fn new(cancellable: bool) -> Self {
        Self { cancellable, header: [0; HEADER], filled: 0, left: 0, ended: false }
    }

    /// 处理一批明文，载荷依次交给 `deliver`。返回错误时，本批里已出现的 END 不得当作正常结束。
    pub fn feed(&mut self, mut input: &[u8], mut deliver: impl FnMut(&[u8])) -> Result<()> {
        while !input.is_empty() {
            if self.left > 0 {
                let (payload, rest) = input.split_at(self.left.min(input.len()));
                deliver(payload);
                self.left -= payload.len();
                input = rest;
                continue;
            }
            let (part, rest) = input.split_at((HEADER - self.filled).min(input.len()));
            self.header[self.filled..][..part.len()].copy_from_slice(part);
            self.filled += part.len();
            input = rest;
            // 长度按大端序编码，未到的字节补零就是下界。非法前缀立即拒绝，帧头完整才执行。
            self.header[self.filled..].fill(0);
            let length = self.check_header()?;
            if self.filled == HEADER {
                self.filled = 0;
                match self.header[0] {
                    DATA => self.left = length,
                    END => self.ended = true,
                    CANCEL => return Err(Fault::new(CANCELLED, "对端取消数据报会话")),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn check_header(&self) -> Result<usize> {
        let [kind, high, low] = self.header;
        if self.ended && kind != HEARTBEAT {
            return Err(Fault::plain("应用 END 之后仍有数据"));
        }
        let length = usize::from(u16::from_be_bytes([high, low]));
        match kind {
            DATA if length > MAX_PAYLOAD => {
                let qualifier = if self.filled == HEADER { "" } else { "至少 " };
                Err(Fault::plain(format!("隧道帧长度非法: {qualifier}{length}")))
            }
            DATA => Ok(length),
            HEARTBEAT | END if length == 0 => Ok(0),
            HEARTBEAT => Err(Fault::plain("心跳帧的载荷必须为空")),
            END => Err(Fault::plain("应用 END 的载荷必须为空")),
            CANCEL if self.cancellable && length == 0 => Ok(0),
            CANCEL if self.cancellable => Err(Fault::plain("会话取消帧的载荷必须为空")),
            _ => Err(Fault::plain(format!("未知帧类型 0x{kind:x}"))),
        }
    }

    pub fn ended(&self) -> bool {
        self.ended
    }

    /// 已交给读取方、但所在 DATA 帧尚未收全的尾部字节数。
    pub(crate) fn unfinished_bytes(&self) -> usize {
        if self.left == 0 {
            return 0;
        }
        let [_, high, low] = self.header;
        usize::from(u16::from_be_bytes([high, low])) - self.left
    }

    /// 没有收到一半的帧。
    pub fn is_complete(&self) -> bool {
        self.filled == 0 && self.left == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
        let [_, high, low] = data_header(payload.len());
        [&[kind, high, low], payload].concat()
    }

    fn decode(cancellable: bool, input: &[u8], step: usize) -> (Vec<u8>, bool, Result<()>) {
        let mut decoder = Decoder::new(cancellable);
        let mut output = Vec::new();
        for part in input.chunks(step) {
            if let Err(fault) = decoder.feed(part, |payload| output.extend(payload)) {
                return (output, false, Err(fault));
            }
        }
        (output, decoder.ended() && decoder.is_complete(), Ok(()))
    }

    #[test]
    fn any_split_yields_the_same_stream() {
        let input = [
            frame(DATA, b"hello "),
            frame(HEARTBEAT, b""),
            frame(DATA, b""),
            frame(DATA, b"world"),
            frame(END, b""),
            frame(HEARTBEAT, b""),
        ]
        .concat();
        for step in 1..=input.len() {
            assert_eq!(decode(false, &input, step), (b"hello world".to_vec(), true, Ok(())));
        }
    }

    #[test]
    fn violations_are_reported_however_they_arrive() {
        for (cancellable, input, message) in [
            (false, [&[DATA, 0x40, 1][..], &[0; 9]].concat(), "隧道帧长度非法: 16385"),
            (false, vec![DATA, 0x41], "隧道帧长度非法: 至少 16640"),
            (false, vec![HEARTBEAT, 1], "心跳帧的载荷必须为空"),
            (false, vec![END, 1], "应用 END 的载荷必须为空"),
            (false, vec![CANCEL], "未知帧类型 0x3"),
            (true, vec![CANCEL, 1], "会话取消帧的载荷必须为空"),
            (true, vec![9], "未知帧类型 0x9"),
            (false, frame(HEARTBEAT, b"x"), "心跳帧的载荷必须为空"),
            (false, frame(END, b"x"), "应用 END 的载荷必须为空"),
            (false, frame(CANCEL, b""), "未知帧类型 0x3"),
            (true, frame(CANCEL, b""), "对端取消数据报会话"),
            (true, frame(CANCEL, b"x"), "会话取消帧的载荷必须为空"),
            (true, frame(9, b""), "未知帧类型 0x9"),
            // END 之后只剩一个字节也能判定，不必等齐帧头。
            (false, [frame(END, b""), vec![DATA]].concat(), "应用 END 之后仍有数据"),
            (true, [frame(END, b""), frame(CANCEL, b"")].concat(), "应用 END 之后仍有数据"),
        ] {
            for step in [1, 2, input.len()] {
                assert_eq!(decode(cancellable, &input, step).2.unwrap_err().to_string(), message);
            }
        }
        assert_eq!(decode(true, &frame(CANCEL, b""), 3).2.unwrap_err().code(), CANCELLED);
    }

    #[test]
    fn a_valid_header_prefix_waits_for_the_last_byte() {
        for header in [data_header(MAX_PAYLOAD), END_FRAME, HEARTBEAT_FRAME, CANCEL_FRAME] {
            let mut decoder = Decoder::new(true);
            // 前一帧的长度字节不能混入下一帧。
            decoder.feed(&frame(DATA, &[0; 257]), |_| {}).unwrap();
            for byte in &header[..2] {
                decoder.feed(&[*byte], |_| unreachable!()).unwrap();
                assert!(!decoder.ended() && !decoder.is_complete());
            }
            let result = decoder.feed(&header[2..], |_| unreachable!());
            if header == CANCEL_FRAME {
                assert_eq!(result.unwrap_err().code(), CANCELLED);
            } else {
                result.unwrap();
                assert_eq!(decoder.ended(), header == END_FRAME);
            }
        }
    }

    #[test]
    fn a_truncated_frame_is_not_a_clean_end() {
        let mut decoder = Decoder::new(false);
        decoder.feed(&frame(DATA, b"abc")[..5], |_| {}).unwrap();
        assert!(!decoder.is_complete());
        let mut decoder = Decoder::new(false);
        decoder.feed(&[frame(END, b""), vec![HEARTBEAT]].concat(), |_| {}).unwrap();
        assert!(decoder.ended() && !decoder.is_complete());
    }
}
