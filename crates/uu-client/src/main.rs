// SPDX-License-Identifier: GPL-3.0-or-later

//! Viewer for one port mapping host: a loopback listener whose connections
//! reach a single TCP target beyond that host.
mod cli;
mod config;
mod daemon;
mod error;
mod events;
mod state;

fn main() -> std::io::Result<std::process::ExitCode> {
    let runtime = tokio::runtime::Runtime::new()?;
    let code = runtime.block_on(cli::run());
    // A name lookup or output that nobody reads must not delay the exit.
    runtime.shutdown_background();
    Ok(code)
}
