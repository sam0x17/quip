//! The foreground process group survives a tmux detach. Bind private
//! entry to one writable client and its unsynchronized foreground pane.
use super::unavailable;
use rustix::process::geteuid;
use std::{
    env, fs, io,
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt},
    },
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::io::AsyncReadExt;

const PROBE_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_REPLY_BYTES: u64 = 64 * 1024;
const CLIENTS: &str = concat!(
    "#{pid} #{pane_id} #{pane_tty} #{session_id} #{window_id} ",
    "#{client_pid} #{client_created} #{client_tty} #{client_flags} ",
    "#{pane_active} #{window_active} #{session_attached} ",
    "#{client_control_mode} #{client_readonly} #{pane_in_mode} ",
    "#{pane_dead} #{window_linked} #{pane_input_off} #{pane_synchronized} ",
    "#{client_key_table}"
);

// Keep the entire validated row. A replacement client on the same tty
// or a move to a new session or window must invalidate the handoff.
#[derive(PartialEq, Eq)]
pub(in crate::terminal) struct Attachment {
    socket: (u64, u64),
    client: String,
}

#[cfg(test)]
impl Attachment {
    pub(super) fn fixture(client: u64) -> Self {
        Self {
            socket: (1, 2),
            client: client.to_string(),
        }
    }
}

fn foreground_client(flags: &str) -> bool {
    // With active-pane the client can route keys to a pane other than
    // the active pane of the window reported by list-clients.
    let mut attached = false;
    let mut focused = false;
    for flag in flags.split(',') {
        match flag {
            "attached" => attached = true,
            "focused" => focused = true,
            "active-pane" | "suspended" | "no-output" => return false,
            _ => {}
        }
    }
    attached && focused
}

fn visible_client<'a>(rows: &'a str, server: &str, pane: &str, tty: &str) -> io::Result<&'a str> {
    let mut matched = None;
    for line in rows.lines() {
        // Preserve empty fields. An unsupported format must never shift
        // another (possibly zero) value into pane_synchronized.
        let fields = line.split(' ').collect::<Vec<_>>();
        let [
            pid,
            id,
            path,
            session,
            window,
            client,
            created,
            client_tty,
            flags,
            state @ ..,
        ] = fields.as_slice()
        else {
            return Err(unavailable());
        };
        if *id != pane && *path != tty {
            continue;
        }
        if matched.is_some()
            || *pid != server
            || *id != pane
            || *path != tty
            || !session
                .strip_prefix('$')
                .is_some_and(|s| s.parse::<u32>().is_ok())
            || !window
                .strip_prefix('@')
                .is_some_and(|s| s.parse::<u32>().is_ok())
            || !client.parse::<u32>().is_ok_and(|n| n > 0)
            || !created.parse::<u64>().is_ok_and(|n| n > 0)
            || !client_tty.starts_with("/dev/")
            || !foreground_client(flags)
            || state != ["1", "1", "1", "0", "0", "0", "0", "0", "0", "0", "root"]
        {
            return Err(unavailable());
        }
        matched = Some(line);
    }
    matched.ok_or_else(unavailable)
}

pub(in crate::terminal) async fn attachment(tty: &str) -> io::Result<Option<Attachment>> {
    if env::var_os("STY").is_some() {
        return Err(unavailable());
    }
    let Some(address) = env::var_os("TMUX") else {
        if env::var_os("TMUX_PANE").is_some()
            || env::var_os("TERM").is_some_and(|term| {
                term.as_bytes().starts_with(b"tmux") || term.as_bytes().starts_with(b"screen")
            })
        {
            return Err(unavailable());
        }
        return Ok(None);
    };
    let pane = env::var("TMUX_PANE").map_err(|_| unavailable())?;
    let (endpoint, _) = address
        .to_str()
        .and_then(|v| v.rsplit_once(','))
        .ok_or_else(unavailable)?;
    let (socket, server) = endpoint.rsplit_once(',').ok_or_else(unavailable)?;
    if !Path::new(socket).is_absolute()
        || server.parse::<u32>().is_err()
        || !pane
            .strip_prefix('%')
            .is_some_and(|id| id.parse::<u32>().is_ok())
    {
        return Err(unavailable());
    }
    let metadata = fs::symlink_metadata(socket)?;
    if !metadata.file_type().is_socket() || metadata.uid() != geteuid().as_raw() {
        return Err(unavailable());
    }
    // Use only system installations, with no inherited search path, shell
    // or terminal descriptors. -N prohibits starting a replacement server.
    let program = [
        "/usr/bin/tmux",
        "/opt/homebrew/bin/tmux",
        "/usr/local/bin/tmux",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file())
    .ok_or_else(unavailable)?;
    let mut child = tokio::process::Command::new(program)
        .env_clear()
        .current_dir("/")
        .args(["-N", "-S", socket, "list-clients", "-F", CLIENTS])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child.stdout.take().ok_or_else(unavailable)?;
    let mut rows = Vec::new();
    let probe = async {
        let n = stdout
            .take(MAX_REPLY_BYTES + 1)
            .read_to_end(&mut rows)
            .await?;
        if n as u64 > MAX_REPLY_BYTES || !child.wait().await?.success() {
            return Err(unavailable());
        }
        Ok(())
    };
    if !matches!(tokio::time::timeout(PROBE_TIMEOUT, probe).await, Ok(Ok(()))) {
        let _ = child.kill().await;
        return Err(unavailable());
    }
    let rows = std::str::from_utf8(&rows).map_err(|_| unavailable())?;
    Ok(Some(Attachment {
        socket: (metadata.dev(), metadata.ino()),
        client: visible_client(rows, server, &pane, tty)?.to_owned(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTIVE: &str = concat!(
        "123 %8 /dev/pts/4 $2 @1 890 1760000000 /dev/pts/7 attached,focused,UTF-8 ",
        "1 1 1 0 0 0 0 0 0 0 root"
    );

    fn check(rows: &str) -> io::Result<&str> {
        visible_client(rows, "123", "%8", "/dev/pts/4")
    }

    #[test]
    fn requires_one_visible_writable_unsynchronized_pane_with_matching_tty() {
        let other = ACTIVE.replace("%8", "%2").replace("pts/4", "pts/6");
        assert_eq!(check(&format!("{other}\n{ACTIVE}\n")).unwrap(), ACTIVE);
        assert!(check("").is_err());
        assert!(check(&format!("{ACTIVE}\n{ACTIVE}")).is_err());
        assert!(check(&ACTIVE.replace("123", "999")).is_err());
        assert!(check(&ACTIVE.replace("%8", "%2")).is_err());
        assert!(check(&ACTIVE.replace("pts/4", "pts/6")).is_err());
        let (identity, _) = ACTIVE.split_once(" 1 1 1 ").unwrap();
        for state in [
            "0 1 1 0 0 0 0 0 0 0 root", // hidden pane
            "1 0 1 0 0 0 0 0 0 0 root", // inactive window
            "1 1 2 0 0 0 0 0 0 0 root", // multiple clients
            "1 1 1 1 0 0 0 0 0 0 root", // control mode
            "1 1 1 0 1 0 0 0 0 0 root", // read only
            "1 1 1 0 0 1 0 0 0 0 root", // e.g. copy mode
            "1 1 1 0 0 0 1 0 0 0 root", // dead pane
            "1 1 1 0 0 0 0 1 0 0 root", // linked window
            "1 1 1 0 0 0 0 0 1 0 root", // input disabled
            "1 1 1 0 0 0 0 0 0 1 root", // synchronized
            "1 1 1 0 0 0 0 0 0  root",  // unknown synchronization
            "1 1 1 0 0 0 0 0 0 root",   // missing field
            "1 1 1 0 0 0 0 0 0 0 prefix",
        ] {
            assert!(check(&format!("{identity} {state}")).is_err(), "{state}");
        }
    }

    #[test]
    fn rejects_unknown_or_independently_routed_clients() {
        for field in [
            "890",
            "1760000000",
            "/dev/pts/7",
            "attached",
            "focused",
            "$2",
            "@1",
        ] {
            assert!(check(&ACTIVE.replace(field, "")).is_err(), "{field}");
        }
        for flag in ["active-pane", "suspended", "no-output"] {
            assert!(check(&ACTIVE.replace("UTF-8", flag)).is_err(), "{flag}");
        }
    }

    #[test]
    fn replacing_a_client_or_moving_the_pane_changes_the_binding() {
        for (field, new) in [
            ("890", "891"),
            ("1760000000", "1760000001"),
            ("/dev/pts/7", "/dev/pts/8"),
            ("$2", "$3"),
            ("@1", "@2"),
        ] {
            let moved = ACTIVE.replace(field, new);
            assert_ne!(check(ACTIVE).unwrap(), check(&moved).unwrap(), "{field}");
        }
    }
}
