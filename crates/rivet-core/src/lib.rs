//! Rivet engine. No UI code: the CLI and GUI both drive it through
//! [`download::download`] / [`download::plan`] plus the shared [`progress`] model.

pub mod auto;
pub mod control;
pub mod download;
pub mod error;
pub mod extract;
pub mod hash;
pub mod helper;
pub mod http;
pub mod install;
pub mod items;
pub mod limits;
pub mod names;
pub mod pool;
pub mod preset;
pub mod progress;
pub mod rangeset;
pub mod route;
mod segmented;
pub mod state;
mod stream;
#[cfg(feature = "torrent")]
pub mod torrent;
pub mod url;

pub use control::Control;
pub use error::{Error, ErrorKind, Result};
pub use rivet_platform::net::NetOptions;
