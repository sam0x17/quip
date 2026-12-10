//! The conservative ceiling of an automatic profile without a matching
//! receipt.

use super::{GIB, MINIMUM_CONTEXT};

/// The kind of host a fallback is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackHost {
    /// Managed oMLX on a Mac with this much unified memory, when known.
    Mac { memory_bytes: Option<u64> },
    /// Managed llama.cpp on a Linux host with a GPU that meets the
    /// requirements.
    Linux,
    /// A user-managed endpoint.
    External,
}

/// The automatic ceiling without a matching receipt: 262,144 tokens on a
/// Mac with 128 GiB or more, whose peak at the estimated real cost is about
/// 70 GiB; 131,072 below that; 32,768 on Linux, the measured lower bound of
/// the RTX 4090 profile; and the configured value for an external endpoint,
/// whose server the user manages.
pub fn conservative_fallback(host: FallbackHost, configured: u64) -> u64 {
    match host {
        FallbackHost::Mac {
            memory_bytes: Some(bytes),
        } if bytes >= 128 * GIB => 262_144,
        FallbackHost::Mac { .. } => 131_072,
        FallbackHost::Linux => MINIMUM_CONTEXT,
        FallbackHost::External => configured,
    }
}
