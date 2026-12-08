//! Places where a test can make pirca die, or tell it to stop, to check what happens next.
//!
//! A commit has to survive losing power at any moment. The only honest way to test that is to
//! stop the process at chosen moments and run it again. In a debug build, setting
//! `PIRCA_CRASH_AT` to the name of a point, or to `name:N` for its Nth visit, aborts the
//! process there.
//!
//! A signal can arrive at any moment too, and a test cannot aim one from outside. Setting
//! `PIRCA_TERM_AT` in the same way makes pirca send itself SIGTERM at the point, as if
//! someone had told it to stop at that very moment.
//!
//! A release build has no such points.

/// Aborts here, or sends this process SIGTERM, if the environment asks for it. `visit`
/// counts from 1.
#[cfg(debug_assertions)]
pub fn point(name: &str, visit: usize) {
    let asked = |variable: &str| std::env::var(variable).is_ok_and(|wanted| wanted == name || wanted == format!("{name}:{visit}"));
    if asked("PIRCA_CRASH_AT") {
        eprintln!("pirca: stopping at crash point {name}, as PIRCA_CRASH_AT asks");
        std::process::abort();
    }
    if asked("PIRCA_TERM_AT") {
        eprintln!("pirca: telling itself to stop at {name}, as PIRCA_TERM_AT asks");
        let _ = crate::sys::send_signal(crate::sys::Pid(std::process::id() as i32), crate::sys::SIGTERM);
    }
}

#[cfg(not(debug_assertions))]
#[inline(always)]
pub fn point(_name: &str, _visit: usize) {}
