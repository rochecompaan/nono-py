//! Command supervision for `nono_py.sandboxed_exec` on macOS.

pub mod capability;
pub mod darwin;
pub mod lifecycle;
pub mod protocol;
#[cfg(target_os = "macos")]
pub mod supervisor;

pub const PROTOCOL_VERSION: u32 = 1;
