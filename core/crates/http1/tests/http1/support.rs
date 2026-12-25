//! 按任意切分驱动解析器，把结果整理成可以比较的 JSON。

use bytes::BytesMut;
use serde_json::{Value, json};
use twinferry_base::Fault;
use twinferry_http1::{Body, BodyReader, Expect, HeadReader, Headers, RequestHead, Version};

pub const LIMIT: Option<usize> = Some(16 * 1024);

/// 固定种子的伪随机数，失败可以重现。
pub struct Random(pub u64);

impl Random {
    pub fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % bound as u64) as usize
    }

    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }
}

/// JSON 里用 U+0000–U+00FF 表示任意字节。
pub fn text(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| char::from(*byte)).collect()
}

pub fn bytes(text: &str) -> Vec<u8> {
    text.chars().map(|char| u8::try_from(u32::from(char)).expect("只表示字节")).collect()
}

pub fn fields(headers: &Headers) -> Value {
    headers.iter().map(|(name, value)| json!([text(name), text(value)])).collect()
}

/// 整块、逐字节和随机切分各跑一遍，结果必须相同。
pub fn every_split(input: &[u8], run: impl Fn(&[&[u8]]) -> Value) -> Value {
    let whole = run(&[input]);
    let single: Vec<_> = input.chunks(1).collect();
    assert_eq!(run(&single), whole, "逐字节到达 {:?}", text(input));
    let mut random = Random(input.len() as u64 + 1);
    for longest in [3, 40, 2000] {
        let mut parts = Vec::new();
        let mut rest = input;
        while !rest.is_empty() {
            let (part, tail) = rest.split_at(rest.len().min(1 + random.below(longest)));
            parts.push(part);
            rest = tail;
        }
        assert_eq!(run(&parts), whole, "随机切分 {:?}", text(input));
    }
    whole
}

/// 对端依次送来的数据。
struct Source<'a> {
    input: BytesMut,
    parts: std::slice::Iter<'a, &'a [u8]>,
}

impl<'a> Source<'a> {
    fn new(parts: &'a [&'a [u8]]) -> Self {
        Self { input: BytesMut::new(), parts: parts.iter() }
    }

    /// 反复调用 `step`，直到有结果；对端先结束时为 `None`。
    fn pull<T>(&mut self, mut step: impl FnMut(&mut BytesMut) -> Result<Option<T>, Fault>) -> Result<Option<T>, Fault> {
        loop {
            if let Some(found) = step(&mut self.input)? {
                return Ok(Some(found));
            }
            let Some(part) = self.parts.next() else { return Ok(None) };
            self.input.extend_from_slice(part);
        }
    }

    /// 读完一份正文，返回尾部。出错时已收到的部分留在 `data` 中。
    fn body(&mut self, reader: &mut BodyReader, data: &mut Vec<u8>) -> Result<Headers, Fault> {
        loop {
            let item = match self.pull(|input| reader.next(input))? {
                Some(item) => item,
                None => reader.finish()?,
            };
            match item {
                Body::Data(part) => {
                    assert!(!part.is_empty());
                    data.extend_from_slice(&part);
                }
                Body::End(trailers) => return Ok(trailers),
            }
        }
    }
}

/// 像服务端那样读一条连接，直到出错、对端结束、请求声明关闭或遇到 CONNECT。
pub fn read_requests(parts: &[&[u8]]) -> Value {
    let mut source = Source::new(parts);
    let mut messages = Vec::new();
    let result = (|| {
        let mut heads = HeadReader::new(LIMIT);
        while let Some(head) = source.pull(|input| heads.request(input))? {
            assert!(!heads.started());
            let mut data = Vec::new();
            let trailers = source.body(&mut BodyReader::new(head.framing, LIMIT), &mut data)?;
            let last = !head.keep_alive || head.method == "CONNECT";
            messages.push(describe(&head, &data, &trailers));
            if last {
                return Ok(());
            }
        }
        assert_eq!(heads.finish().is_err(), heads.started());
        heads.finish()
    })();
    match result {
        Ok(()) => {
            // CONNECT 或关闭之后到达的数据也属于剩余输入。
            let rest = source.input.iter().chain(source.parts.copied().flatten()).copied().collect::<Vec<_>>();
            json!({ "messages": messages, "rest": text(&rest) })
        }
        Err(fault) => json!({ "messages": messages, "error": fault.code() }),
    }
}

fn describe(head: &RequestHead, data: &[u8], trailers: &Headers) -> Value {
    let mut message = json!({
        "method": head.method,
        "target": head.target,
        "version": if head.version == Version::Http11 { "1.1" } else { "1.0" },
        "headers": fields(&head.headers),
        "keep_alive": head.keep_alive,
        "body": text(data),
        "trailers": fields(trailers),
    });
    match head.expect {
        Expect::None => {}
        Expect::Continue => message["expect"] = json!("continue"),
        Expect::Unsupported => message["expect"] = json!("unsupported"),
    }
    if head.missing_host {
        message["missing_host"] = json!(true);
    }
    message
}

/// 读一份响应，随后对端关闭。
pub fn read_response(parts: &[&[u8]], method: &str, limit: Option<usize>) -> Value {
    let mut source = Source::new(parts);
    let mut heads = HeadReader::new(limit);
    let mut out = json!({});
    let result = (|| {
        let Some(head) = source.pull(|input| heads.response(input, method))? else { return heads.finish() };
        let mut data = Vec::new();
        let trailers = source.body(&mut BodyReader::new(head.framing, limit), &mut data);
        out["response"] = json!({
            "status": head.status, "reason": text(&head.reason), "headers": fields(&head.headers),
            "body": text(&data), "complete": trailers.is_ok(),
        });
        out["response"]["trailers"] = fields(&trailers?);
        Ok(())
    })();
    if let Err(fault) = result {
        out["error"] = json!(fault.code());
    }
    out
}
