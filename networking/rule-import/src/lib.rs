//! Isolated, one-shot parser. The host supplies bytes, never a path.
//! Only declarative routing data crosses the boundary in the other direction.

mod config;
mod mrs;
mod rules;
mod yaml;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use std::io::{self, Read, Write};

const MAX_SOURCE: usize = 8 * 1024 * 1024;
const MAX_REQUEST: usize = MAX_SOURCE.div_ceil(3) * 4 + 4096;
const MAX_OUTPUT: usize = 32 * 1024 * 1024;
const MAX_RULES: usize = 100_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    format: String,
    behavior: String,
    data: String,
}

fn parse(input: &[u8]) -> Result<Vec<u8>, String> {
    if input.len() > MAX_REQUEST {
        return Err("导入请求过大".into());
    }
    let req: Request = serde_json::from_slice(input).map_err(|_| "导入请求格式错误")?;
    let data = STANDARD.decode(req.data).map_err(|_| "规则数据编码错误")?;
    if data.is_empty() || data.len() > MAX_SOURCE {
        return Err("规则源为空或超过 8 MiB".into());
    }
    let output = config::import(&req.format, &req.behavior, &data)?;
    let encoded = serde_json::to_vec(&output).map_err(|_| "规则编码失败")?;
    if encoded.len() >= MAX_OUTPUT {
        return Err("解析结果超过 32 MiB".into());
    }
    Ok(encoded)
}

/// `twinferry-core subscription parse`：解析标准输入里的一份规则。
pub fn main() -> ! {
    std::process::exit(if serve().is_ok() { 0 } else { 1 })
}

fn serve() -> io::Result<()> {
    let mut input = Vec::new();
    io::stdin().take((MAX_REQUEST + 1) as u64).read_to_end(&mut input)?;
    let mut out = io::stdout().lock();
    match parse(&input) {
        Ok(data) => out.write_all(&data)?,
        Err(message) => serde_json::to_writer(&mut out, &serde_json::json!({"error":message}))?,
    }
    writeln!(out)
}
