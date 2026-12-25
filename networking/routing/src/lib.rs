//! 按规则、线路状态和近期结果选择直连或线路。

mod connect;
mod faults;
mod health;
mod learning;
mod line;
mod network;
mod order;
mod path;
mod selection;
#[cfg(test)]
mod testing;

pub use learning::Learned;
pub use network::{Datagrams, Network, Notify, Options, Purpose, Ready};
pub use path::{Destination, Path, Watch};
