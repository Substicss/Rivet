//! OS abstraction layer. Everything Windows-specific that the engine needs lives
//! here behind small, platform-neutral functions and types, so a Linux backend can
//! be added without touching `rivet-core`.

pub mod fs;
pub mod limits;
pub mod net;
pub mod process;
pub mod storage;
pub mod time;
