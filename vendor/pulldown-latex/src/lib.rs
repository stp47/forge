#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

mod alphabet;
pub mod compat;
pub mod config;
pub mod event;
pub mod mathml;
pub mod parser;

#[doc(inline)]
pub use config::RenderConfig;
#[doc(inline)]
pub use event::Event;
#[doc(inline)]
pub use mathml::{push_mathml, write_mathml};
#[doc(inline)]
pub use parser::{error::ParserError, storage::Storage, Parser};

#[cfg(test)]
mod tests;
