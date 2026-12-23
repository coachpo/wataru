//! 仅用于隔离的离线集成验收，不能提供 UU 网络或真实身份。
#[path = "../tests/support/mod.rs"]
mod support;

use serde_json::json;
use std::path::PathBuf;
use support::{Fixture, Result};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let dir = PathBuf::from(args.next().ok_or("usage: uu-fixture DIR [ICE_JSON]")?);
    let ice = match args.next() {
        Some(file) => serde_json::from_slice(&tokio::fs::read(file).await?)?,
        None => json!({"iceServers":[], "force_relay":false}),
    };
    if args.next().is_some() {
        return Err("usage: uu-fixture DIR [ICE_JSON]".into());
    }
    let server = Fixture::bind(&dir, ice).await?;
    println!(
        "{}",
        json!({"ready":true, "provider":server.socket, "ca":server.ca})
    );
    server.run().await
}
