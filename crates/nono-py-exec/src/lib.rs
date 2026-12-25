//! Command supervision for `nono_py.sandboxed_exec` on macOS.

pub mod capability;
pub mod darwin;
pub mod protocol;

pub const PROTOCOL_VERSION: u32 = 1;
