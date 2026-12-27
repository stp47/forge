mod auth;
pub mod bind;
mod bus;
pub mod config;
pub mod engine;
mod git;
pub mod limits;
pub mod routes;
mod settings;
pub mod slash;
mod storage;
pub mod store;

pub use config::{Config, VERSION};
pub use routes::router;
pub use store::{App, Session};

fn fnv64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}
