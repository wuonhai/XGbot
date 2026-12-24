//! Zero-sized compile-time capability tokens inspired by Blood's Effect System.
//!
//! Pure subsystems (`security`, `sse`, `audit`, `verify`) accept no capability tokens,
//! guaranteeing at compile time that they cannot perform filesystem or network I/O.
//! Only the process entrypoint (`main`) constructs `HostCaps` and passes explicit
//! least-privilege tokens to I/O-performing layers.

#[derive(Clone, Copy, Debug)]
pub struct FsCap(());

#[derive(Clone, Copy, Debug)]
pub struct NetCap(());

#[derive(Clone, Copy, Debug)]
pub struct ClockCap(());

#[derive(Clone, Copy, Debug)]
pub struct HostCaps {
    pub fs: FsCap,
    pub net: NetCap,
    pub clock: ClockCap,
}

impl HostCaps {
    /// Mint root host capabilities (invoked exclusively from `main` or integration tests).
    #[inline]
    pub const fn root() -> Self {
        Self {
            fs: FsCap(()),
            net: NetCap(()),
            clock: ClockCap(()),
        }
    }
}

#[inline]
pub fn now_unix_ms(_clock: ClockCap) -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
