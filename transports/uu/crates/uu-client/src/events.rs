// SPDX-License-Identifier: GPL-3.0-or-later

//! Interface for a supervising program: one JSON object per line on stdout.
//! On stdin, a line asks for the current state and the end means that nobody
//! needs this process any more.

use crate::state::State;
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, BufRead, Write},
    os::{fd::AsFd, unix::fs::FileTypeExt},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    sync::watch,
    time::{MissedTickBehavior, interval},
};
use tokio_util::sync::CancellationToken;
use uu_mapping::Stats;

pub fn emit(event: &Value) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{event}")?;
    out.flush()
}

pub fn result(data: Value) -> Value {
    json!({"event":"result","data":data})
}

/// Whether another program reads stdout, rather than a file keeping it.
pub fn piped() -> io::Result<bool> {
    let kind = File::from(io::stdout().as_fd().try_clone_to_owned()?)
        .metadata()?
        .file_type();
    Ok(kind.is_fifo() || kind.is_socket())
}

/// What arrives on stdin.
pub struct Supervisor {
    pub closed: CancellationToken,
    /// Lines so far, each a request for the state at that moment.
    pub asked: watch::Receiver<u64>,
}

impl Supervisor {
    /// Reads in a plain thread, because the runtime cannot abandon a blocking
    /// read of its own when the process ends first.
    pub fn listen() -> Self {
        let closed = CancellationToken::new();
        let token = closed.clone();
        let (count, asked) = watch::channel(0);
        std::thread::spawn(move || {
            for line in io::stdin().lock().split(b'\n') {
                if line.is_err() {
                    break;
                }
                count.send_modify(|n| *n += 1);
            }
            token.cancel();
        });
        Self { closed, asked }
    }
}

/// Everything a status reader sees.
pub fn record(state: &State, stats: &Stats) -> Value {
    let mut record = json!(state);
    record["channels"] = json!(state.channels.snapshot());
    record["streams"] = json!(stats.snapshot());
    record
}

/// Publish state changes at once, changed stream counters every second and an
/// answer to every request. Returns only when stdout takes no more.
pub async fn report(
    mut state: watch::Receiver<State>,
    stats: Arc<Stats>,
    mut asked: watch::Receiver<u64>,
) -> io::Result<()> {
    let mut out = tokio::io::stdout();
    let private_pipe = piped()?;
    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last = Value::Null;
    loop {
        tokio::select! {
            Ok(())=state.changed()=>{}
            Ok(())=asked.changed()=>{}
            _=tick.tick()=>{}
        }
        // Read before the state, which is then no older than the request.
        let answered = *asked.borrow_and_update();
        let current = {
            let state = state.borrow_and_update();
            let mut value = record(&state, &stats);
            if private_pipe {
                value["outside"] = json!(state.outside);
            }
            value
        };
        let event = json!({"event":"state","asked":answered,"state":current});
        if event != last {
            out.write_all(format!("{event}\n").as_bytes()).await?;
            out.flush().await?;
            last = event;
        }
    }
}
