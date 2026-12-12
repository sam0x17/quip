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
//! So no pipe that this crate makes for a child is made while this crate
//! starts a process. Only the two must not meet: pipes may be made side by
//! side, and processes started side by side. A start whose pipes already
//! exist goes through [`shared`], beside other such starts, and its pipes are
//! made through [`exclusive`], as is a start that makes its own, such as one
//! with `Stdio::piped()`. A process started elsewhere in the same program
//! can still inherit a pipe from that gap: closing descriptors a process does
//! not own takes `unsafe` code, which the workspace forbids. Linux makes
//! pipes close-on-exec at once, so there the lock only orders the starts.

use std::sync::{PoisonError, RwLock};

/// Held shared by starts that make no pipe, and alone by everything else.
static STARTS: RwLock<()> = RwLock::new(());

/// Run `make`, which makes the pipes of a child and may also start it, while
/// no other thread makes pipes or starts a process through this module.
/// `make` waits for nothing but its pipes and its start.
pub(crate) fn exclusive<T>(make: impl FnOnce() -> T) -> T {
    // A start that panicked holds no pipe in its gap any longer.
    let _held = STARTS.write().unwrap_or_else(PoisonError::into_inner);
    make()
}

/// Run `start`, which starts a child whose pipes already exist, while no
/// other thread makes pipes through this module; other such starts may run
/// at the same time. `start` makes no pipe itself: its command takes no
/// `Stdio::piped()` and names its program by an absolute path, so that the
/// standard library starts it with `posix_spawn`, which makes none either.
pub(crate) fn shared<T>(start: impl FnOnce() -> T) -> T {
    let _held = STARTS.read().unwrap_or_else(PoisonError::into_inner);
    start()
}
