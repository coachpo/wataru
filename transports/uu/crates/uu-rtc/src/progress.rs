// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-attempt channel evidence, sampled by the supervising process.
//! No peer-supplied strings or wire identifiers are stored here.
use serde::Serialize;
use std::sync::{Arc, Mutex};
use uu_wire::{ControlKind, FileKind, KeyType};

#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    #[default]
    Joining,
    Room,
    ToolGranted,
    Offer,
    Answer,
    Ice,
    Dtls,
    Sctp,
    OpeningChannels,
    Ready,
}

#[derive(Clone, Copy, Default, Debug, Serialize)]
pub struct ChannelReport {
    pub stage: Stage,
    pub control_ack: bool,
    pub file_ack: bool,
    pub control_received: bool,
    pub tool_status: bool,
    pub selection: bool,
    pub inventory: bool,
    pub echo_requests: u64,
    pub echo_replies: u64,
    pub control_other: u64,
    pub syn_written: u64,
    pub ack_received: u64,
    pub last_ack_keys: Option<[KeyType; 3]>,
    pub ignored: u64,
    pub file_text: u64,
    pub file_other: u64,
    pub data_acks: u64,
    pub unknown_kind: u64,
    pub invalid: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Progress(Arc<Mutex<ChannelReport>>);

impl Progress {
    pub fn snapshot(&self) -> ChannelReport {
        *self.0.lock().unwrap()
    }

    pub fn stage(&self, stage: Stage) {
        self.update(|s| s.stage = stage);
    }

    pub(crate) fn update(&self, f: impl FnOnce(&mut ChannelReport)) {
        f(&mut self.0.lock().unwrap());
    }

    pub(crate) fn control(&self, kind: &ControlKind) {
        self.update(|s| {
            s.control_received = true;
            match kind {
                ControlKind::Selection => s.selection = true,
                ControlKind::Inventory => s.inventory = true,
                ControlKind::Status => s.tool_status = true,
                ControlKind::EchoRequest => s.echo_requests += 1,
                ControlKind::EchoReply => s.echo_replies += 1,
                ControlKind::Other => s.control_other += 1,
            }
        });
    }

    pub(crate) fn received(&self, kind: FileKind) {
        if kind == FileKind::Mapping {
            return;
        }
        self.update(|s| {
            match kind {
                FileKind::Mapping => return,
                FileKind::SynAck(shape) => {
                    s.ack_received += 1;
                    s.last_ack_keys = Some(shape);
                    return;
                }
                FileKind::Other => s.file_other += 1,
                FileKind::DataAck => s.data_acks += 1,
                FileKind::Unknown => s.unknown_kind += 1,
            }
            s.ignored += 1;
        });
    }
}
