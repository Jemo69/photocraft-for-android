//! The last-resort panic barrier around file import/export (AGENTS.md › Never crash: the app
//! shell catches an escaped panic, reports it as an error and keeps the document).
//!
//! The desktop shell has the same guard (`apps/photocraft/src/crash_guard.rs`): commands must
//! return `Err` rather than panic (`Session::execute` does that for dispatch), but a bug escaping
//! into import/export must not take the Activity down with it — on Android a dead process loses
//! unsaved work with no chance to save.

use std::panic::{AssertUnwindSafe, catch_unwind};

/// Log every panic (with its location) before the default hook prints it to logcat.
pub fn install_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("PhotoCraft internal error: {info}");
        default(info);
    }));
}

/// Run `f`; a panic inside it becomes an `Err` naming `what`.
/// `panic = "unwind"` is the workspace default, so the unwind reaches this boundary.
pub fn guard<T>(what: &str, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err(format!("{what} failed with an internal error (logged); your open documents are unchanged")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_turns_a_panic_into_an_error() {
        let r: Result<(), String> = guard("Open", || panic!("boom"));
        assert!(r.unwrap_err().contains("Open failed"));
        assert_eq!(guard("Open", || Ok(3)), Ok(3));
        assert_eq!(guard::<()>("Open", || Err("bad file".into())), Err("bad file".into()));
    }
}
