#![no_main]
//! Coverage-guided fuzz target: the decode path MUST NOT panic, hang, or exhaust
//! memory on arbitrary input. It may return any `Ok`/`Err` — it just must not
//! crash the process.
//!
//! Run (Linux / CI, nightly toolchain + cargo-fuzz):
//!   cargo install cargo-fuzz
//!   cargo +nightly fuzz run decode
//!
//! On native Windows libFuzzer is awkward; use the dependency-free fuzz harness
//! in `cargo test` (split::fuzz) there, or run this target under WSL.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = vsk::split::decompress_file(data);
});
