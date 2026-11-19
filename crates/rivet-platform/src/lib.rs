//! OS abstraction layer. Everything Windows-specific that the engine needs lives
//! here behind small, platform-neutral functions and types, so a Linux backend can
//! be added without touching `rivet-core`.

pub mod defender;
pub mod elevate;
pub mod fs;
pub mod limits;
pub mod net;
pub mod power;
pub mod process;
pub mod shell;
pub mod signals;
pub mod storage;
pub mod time;
