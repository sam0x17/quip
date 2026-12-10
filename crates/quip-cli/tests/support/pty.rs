//! Pseudo-terminals for tests that start the CLI as a terminal client.

use std::os::fd::OwnedFd;

/// A pseudo-terminal pair: the controlling side and the terminal a child
/// uses as its stdin and stdout.
pub fn terminal() -> (OwnedFd, OwnedFd) {
    use rustix::{
        fs::{Mode, OFlags},
        pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    };
    let controller = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&controller).unwrap();
    unlockpt(&controller).unwrap();
    let name = ptsname(&controller, Vec::new()).unwrap();
    let terminal = rustix::fs::open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    (controller, terminal)
}

/// Everything the child wrote to its terminal, read once it has exited.
/// The caller still holds a terminal descriptor: macOS discards unread
/// output when the last one closes.
pub fn drain(controller: &OwnedFd) -> Vec<u8> {
    use rustix::fs::{OFlags, fcntl_setfl};
    fcntl_setfl(controller, OFlags::RDWR | OFlags::NONBLOCK).unwrap();
    let mut output = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        match rustix::io::read(controller, &mut buffer) {
            Ok(0) | Err(_) => return output,
            Ok(count) => output.extend_from_slice(&buffer[..count]),
        }
    }
}
