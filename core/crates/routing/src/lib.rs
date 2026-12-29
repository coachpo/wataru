//! 按规则、线路状态和近期结果选择直连或线路。

mod connect;
mod decide;
mod faults;
mod health;
mod learning;
mod lease;
mod line;
mod network;
mod order;
mod path;
mod router;
mod selection;
#[cfg(test)]
mod testing;

pub use decide::{Preview, Purpose, preview};
pub use faults::REJECTED;
pub use learning::Learned;
pub use lease::{Lease, LineID, Released};
pub use line::Health;
pub use network::{Limits, Network, Notify, Options, Ready};
pub use path::{Destination, Path, Watch};
pub use router::{Candidate, Datagrams, Permit, Router};
pub use selection::LineReport;
