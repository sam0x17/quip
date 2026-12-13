//! Making pipes apart from starting processes.
//!
//! macOS has no `pipe2`, so the standard library makes a pipe with `pipe`
//! and only then marks each end close-on-exec. A process that another
//! thread starts in between inherits both ends and keeps them through its
//! `exec`. When concurrent `bash` calls started their commands that way, a
//! command could hold another call's output pipe after that call had
//! stopped its own process group, so the call could not see its output end
//! and reported its outcome as unknown. A long-lived process that inherited
//! a pipe, such as a job's spooler or an MCP server, could keep a finished
//! call waiting for its output until its timeout.
//!
//! The daemon, tool hosts, local engines and external providers use one
//! process-wide lock. Use [`shared`] for a start with prepared descriptors
//! and [`exclusive`] to make pipes or start a child with `Stdio::piped()`.
//! Release the lock as soon as the child starts.
//! Waiting for a child or retrying a failed start under the lock would
//! block unrelated tools. The two supported systems share this code.

use std::sync::{PoisonError, RwLock};

/// Held shared by starts that make no pipe, and alone by everything else.
static STARTS: RwLock<()> = RwLock::new(());

/// Run `make`, which makes the pipes of a child and may also start it, while
/// no other thread makes pipes or starts a process through this module.
/// `make` waits for nothing but its pipes and its start.
pub fn exclusive<T>(make: impl FnOnce() -> T) -> T {
    // A start that panicked holds no pipe in its gap any longer.
    let _held = STARTS.write().unwrap_or_else(PoisonError::into_inner);
    make()
}

/// Run `start`, which starts a child whose pipes already exist, while no
/// other thread makes pipes through this module; other such starts may run
/// at the same time. `start` makes no pipe itself: its command takes no
/// `Stdio::piped()` and names its program by an absolute path, so that the
/// standard library starts it with `posix_spawn`, which makes none either.
pub fn shared<T>(start: impl FnOnce() -> T) -> T {
    let _held = STARTS.read().unwrap_or_else(PoisonError::into_inner);
    start()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_creation_excludes_other_starts_but_prepared_starts_can_overlap() {
        exclusive(|| {
            assert!(STARTS.try_read().is_err());
            assert!(STARTS.try_write().is_err());
        });
        shared(|| {
            assert!(STARTS.try_write().is_err());
            assert!(STARTS.try_read().is_ok());
        });
    }
}
