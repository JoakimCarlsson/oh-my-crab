//! The ids of traces and spans: random enough to tell runs apart, made without a random number
//! source of their own, from the time, the process and a counter.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

/// How many ids this process has made, so two made in the same instant differ.
static MADE: AtomicU64 = AtomicU64::new(0);

/// Sixty-four bits that differ for every call: the time, the process and a counter, hashed with
/// a key the standard library draws at random.
fn word() -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u128(crate::span::now_nanos() as u128);
    hasher.write_u32(std::process::id());
    hasher.write_u64(MADE.fetch_add(1, Ordering::Relaxed));
    hasher.finish()
}

/// A new trace id: 32 hex digits.
pub(crate) fn trace_id() -> String {
    format!("{:016x}{:016x}", word(), word())
}

/// A new span id: 16 hex digits.
pub(crate) fn span_id() -> String {
    format!("{:016x}", word())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ids have their lengths and do not repeat.
    #[test]
    fn ids_are_fresh() {
        let (a, b) = (trace_id(), trace_id());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        assert_eq!(span_id().len(), 16);
        assert_ne!(span_id(), span_id());
    }
}
