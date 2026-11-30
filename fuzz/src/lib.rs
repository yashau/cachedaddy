//! The harness cachedaddy's fuzz targets share (`fuzz_targets/`, run with `cargo fuzz`; see
//! AGENTS.md, "Fuzzing").
//!
//! Every target checks invariants beyond "does not panic": what a parser returns is consistent,
//! a rewritten document still parses, and what can be written and read back round-trips. A
//! target's allocations are bounded by libFuzzer's `-malloc_limit_mb` (the `fuzz:run` task sets
//! it), so an input that makes a parser allocate without bound is a crash too.

pub mod protocol;

/// Splits `data` at the first `marker`: the part before it and the part after it, or all of
/// `data` and nothing.
#[must_use]
pub fn split_at<'a>(data: &'a [u8], marker: &[u8]) -> (&'a [u8], &'a [u8]) {
    data.windows(marker.len())
        .position(|window| window == marker)
        .map_or((data, &[][..]), |at| {
            (&data[..at], &data[at + marker.len()..])
        })
}
