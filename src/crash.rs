//! Places where a test can make pirca die, to check what the next run finds.
//!
//! A commit has to survive losing power at any moment. The only honest way to test that is to
//! stop the process at chosen moments and run it again. In a debug build, setting
//! `PIRCA_CRASH_AT` to the name of a point, or to `name:N` for its Nth visit, aborts the
//! process there. A release build has no such points.

/// Aborts here if the environment asks for it. `visit` counts from 1.
#[cfg(debug_assertions)]
pub fn point(name: &str, visit: usize) {
    let Ok(wanted) = std::env::var("PIRCA_CRASH_AT") else { return };
    if wanted == name || wanted == format!("{name}:{visit}") {
        eprintln!("pirca: stopping at crash point {wanted}, as PIRCA_CRASH_AT asks");
        std::process::abort();
    }
}

#[cfg(not(debug_assertions))]
#[inline(always)]
pub fn point(_name: &str, _visit: usize) {}
