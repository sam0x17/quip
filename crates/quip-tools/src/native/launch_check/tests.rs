use super::*;
use std::{
    os::unix::fs::symlink,
    slice,
    thread::sleep,
    time::{Duration, SystemTime},
};

/// Verifies one file and counts how often it was read again.
fn counted(launch: &LaunchFile) -> (Result<(), LaunchCheckError>, usize) {
    let mut reads = 0;
    let result = verify_with(slice::from_ref(launch), |file, size| {
        reads += 1;
        hash(file, size)
    });
    (result, reads)
}

/// A launch of a file written just now, as if it had been hashed after the
/// racy window.
fn settled(path: &Path) -> LaunchFile {
    let mut launch = LaunchFile::digest(path, 1024).unwrap();
    assert!(
        launch.identity.racy,
        "a file written just now is in the racy window"
    );
    launch.identity.racy = false;
    launch
}

fn point(link: &Path, target: &Path) {
    let _ = fs::remove_file(link);
    symlink(target, link).unwrap();
}

fn modified(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

fn set_modified(path: &Path, time: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

#[test]
fn an_identity_records_the_canonical_path_size_and_digest() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server.sh");
    fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    let identity = digest_file(&path, 1024).unwrap();
    assert_eq!(identity.path, fs::canonicalize(&path).unwrap());
    assert_eq!(identity.size, 17);
    assert_eq!(
        identity.sha256,
        <[u8; 32]>::from(Sha256::digest(b"#!/bin/sh\nexit 0\n"))
    );
    let metadata = fs::metadata(&path).unwrap();
    assert_eq!(
        (identity.dev, identity.ino),
        (metadata.dev(), metadata.ino())
    );
    assert!(identity.racy);

    // A symlink is resolved, so the identity names the file it leads to,
    // while a launch file keeps the path the launch names.
    let link = directory.path().join("link");
    symlink(&path, &link).unwrap();
    assert_eq!(digest_file(&link, 1024).unwrap(), identity);
    assert_eq!(
        LaunchFile::digest(&link, 1024).unwrap(),
        LaunchFile {
            path: link,
            identity
        }
    );
}

#[test]
fn an_identity_is_equal_whether_or_not_it_was_racy() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server.sh");
    fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    let racy = digest_file(&path, 1024).unwrap();
    assert!(racy.racy);
    // The same file hashed again after the window, without waiting for it.
    let settled = FileIdentity {
        racy: false,
        ..racy.clone()
    };
    let hashed = |identity: &FileIdentity| {
        let mut hasher = std::hash::DefaultHasher::new();
        identity.hash(&mut hasher);
        hasher.finish()
    };
    assert_eq!(racy, settled);
    assert_eq!(hashed(&racy), hashed(&settled));
    assert_eq!(
        LaunchFile {
            path: path.clone(),
            identity: racy.clone()
        },
        LaunchFile {
            path: path.clone(),
            identity: settled.clone()
        }
    );

    // Every other field still counts.
    let others = [
        FileIdentity {
            path: directory.path().join("other"),
            ..settled.clone()
        },
        FileIdentity {
            size: settled.size + 1,
            ..settled.clone()
        },
        FileIdentity {
            sha256: [0; 32],
            ..settled.clone()
        },
        FileIdentity {
            dev: settled.dev ^ 1,
            ..settled.clone()
        },
        FileIdentity {
            ino: settled.ino ^ 1,
            ..settled.clone()
        },
        FileIdentity {
            mtime_ns: settled.mtime_ns + 1,
            ..settled.clone()
        },
        FileIdentity {
            ctime_ns: settled.ctime_ns + 1,
            ..settled.clone()
        },
    ];
    for other in others {
        assert_ne!(other, settled);
    }
}

#[test]
fn an_unchanged_file_passes_without_being_read_once_it_has_settled() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server.sh");
    fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    let mut launch = LaunchFile::digest(&path, 1024).unwrap();
    // Inside the racy window the status proves nothing, so the file is read.
    assert_eq!(counted(&launch), (Ok(()), 1));
    launch.identity.racy = false;
    assert_eq!(counted(&launch), (Ok(()), 0));
    assert_eq!(verify(&[launch.clone(), launch]), Ok(()));
}

#[test]
fn a_file_that_changed_long_before_it_was_hashed_is_checked_by_its_status() {
    let launch = LaunchFile::digest(Path::new("/bin/sh"), 256 << 20).unwrap();
    assert!(!launch.identity.racy);
    assert_eq!(counted(&launch), (Ok(()), 0));
}

#[test]
fn a_same_size_rewrite_that_keeps_the_modification_time_fails() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server.sh");
    fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    let launch = settled(&path);
    let before = modified(&path);
    // Let a coarse filesystem clock move on, so the rewrite's status change
    // time differs from the one recorded.
    sleep(Duration::from_millis(50));
    fs::write(&path, b"#!/bin/sh\nexit 1\n").unwrap();
    set_modified(&path, before);
    let metadata = fs::metadata(&path).unwrap();
    assert_eq!(
        (metadata.ino(), metadata.len(), modified(&path)),
        (launch.identity.ino, launch.identity.size, before)
    );
    assert_eq!(
        counted(&launch),
        (Err(LaunchCheckError::ExecutableChanged), 1)
    );

    // The same bytes written back are the same identity again.
    fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    assert_eq!(counted(&launch), (Ok(()), 1));
}

#[test]
fn a_renamed_replacement_or_a_symlink_in_place_of_the_file_fails() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server.sh");
    fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    let launch = settled(&path);

    // Another file of the same size and modification time renamed over it.
    let other = directory.path().join("other");
    fs::write(&other, b"#!/bin/sh\nexit 1\n").unwrap();
    set_modified(&other, modified(&path));
    fs::rename(&other, &path).unwrap();
    assert_eq!(
        verify(slice::from_ref(&launch)),
        Err(LaunchCheckError::ExecutableChanged)
    );

    // A symlink to a file with the trusted content is not opened at all.
    let copy = directory.path().join("copy");
    fs::write(&copy, b"#!/bin/sh\nexit 0\n").unwrap();
    point(&path, &copy);
    assert_eq!(
        counted(&launch),
        (Err(LaunchCheckError::ExecutableChanged), 0)
    );
    let mut racy = launch.clone();
    racy.identity.racy = true;
    assert_eq!(
        counted(&racy),
        (Err(LaunchCheckError::ExecutableChanged), 0)
    );

    // So is a missing file or a directory in its place.
    fs::remove_file(&path).unwrap();
    assert_eq!(
        verify(slice::from_ref(&launch)),
        Err(LaunchCheckError::ExecutableChanged)
    );
    fs::create_dir(&path).unwrap();
    assert_eq!(
        verify(slice::from_ref(&launch)),
        Err(LaunchCheckError::ExecutableChanged)
    );
}

#[test]
fn a_path_whose_symlink_now_leads_elsewhere_fails() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    // A virtual environment's interpreter runs by its link path.
    let interpreter = root.join("python3.12");
    fs::write(&interpreter, b"interpreter").unwrap();
    fs::create_dir_all(root.join("venv/bin")).unwrap();
    let link = root.join("venv/bin/python");
    point(&link, &interpreter);
    let launch = settled(&link);
    assert_eq!(launch.path, link);
    assert_eq!(
        launch.identity.path,
        fs::canonicalize(&interpreter).unwrap()
    );
    assert_eq!(counted(&launch), (Ok(()), 0));

    // Pointed at another file, even one with the same bytes, the link fails
    // without being read; pointed back, it passes again.
    let copy = root.join("copy");
    fs::write(&copy, b"interpreter").unwrap();
    point(&link, &copy);
    assert_eq!(
        counted(&launch),
        (Err(LaunchCheckError::ExecutableChanged), 0)
    );
    point(&link, &interpreter);
    assert_eq!(counted(&launch), (Ok(()), 0));

    // A symlinked directory on the way to a referenced file counts too.
    for version in ["lib-1", "lib-2"] {
        fs::create_dir(root.join(version)).unwrap();
        fs::write(root.join(version).join("server.js"), b"console.log(1)").unwrap();
    }
    point(&root.join("lib"), &root.join("lib-1"));
    let script = root.join("lib/./server.js");
    let files = [launch, settled(&script)];
    assert_eq!(verify(&files), Ok(()));
    point(&root.join("lib"), &root.join("lib-2"));
    assert_eq!(
        verify(&files),
        Err(LaunchCheckError::ReferencedChanged(
            root.join("lib/server.js")
        ))
    );
}

/// Sets a path's permission bits.
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_file_that_cannot_be_read_is_unreadable_rather_than_changed() {
    if rustix::process::geteuid().is_root() {
        // Permission bits do not stop the superuser.
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::create_dir(root.join("bin")).unwrap();
    let path = root.join("bin/server.sh");
    fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    let launch = settled(&path);

    // The file itself cannot be opened.
    chmod(&path, 0o000);
    let error = verify(slice::from_ref(&launch)).unwrap_err();
    chmod(&path, 0o755);
    assert_eq!(
        error,
        LaunchCheckError::Unreadable {
            path: path.clone(),
            kind: io::ErrorKind::PermissionDenied
        }
    );
    assert_eq!(
        error.to_string(),
        format!("cannot read {}: permission denied", path.display())
    );

    // A directory on the way cannot be searched.
    chmod(&root.join("bin"), 0o000);
    let error = verify(slice::from_ref(&launch)).unwrap_err();
    chmod(&root.join("bin"), 0o755);
    assert_eq!(
        error,
        LaunchCheckError::Unreadable {
            path: path.clone(),
            kind: io::ErrorKind::PermissionDenied
        }
    );

    // Reading the file again fails.
    let mut racy = launch.clone();
    racy.identity.racy = true;
    let failure = || io::Error::from_raw_os_error(rustix::io::Errno::IO.raw_os_error());
    assert_eq!(
        verify_with(slice::from_ref(&racy), |_, _| Err(failure())),
        Err(LaunchCheckError::Unreadable {
            path: path.clone(),
            kind: failure().kind()
        })
    );
    assert_eq!(verify(slice::from_ref(&launch)), Ok(()));
}

#[test]
fn a_socket_in_place_of_the_file_is_a_change() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().canonicalize().unwrap().join("server");
    fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    let launch = settled(&path);
    fs::remove_file(&path).unwrap();
    let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    assert_eq!(
        verify(slice::from_ref(&launch)),
        Err(LaunchCheckError::ExecutableChanged)
    );
}

#[test]
fn an_error_names_the_executable_or_the_referenced_file_that_changed() {
    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join("node");
    let script = directory.path().join("server.js");
    fs::write(&executable, b"interpreter").unwrap();
    fs::write(&script, b"console.log(1)").unwrap();
    let files = [settled(&executable), settled(&script)];
    assert_eq!(verify(&files), Ok(()));

    fs::write(&script, b"console.log(2)").unwrap();
    let error = verify(&files).unwrap_err();
    assert_eq!(error, LaunchCheckError::ReferencedChanged(script.clone()));
    assert_eq!(
        error.to_string(),
        format!(
            "referenced file {} changed since it was trusted",
            script.display()
        )
    );

    fs::write(&executable, b"interpreter 2").unwrap();
    let error = verify(&files).unwrap_err();
    assert_eq!(error, LaunchCheckError::ExecutableChanged);
    assert_eq!(error.to_string(), "executable changed since it was trusted");
}

#[test]
fn a_launch_lists_its_executable_then_its_arguments_by_absolute_paths() {
    let directory = tempfile::tempdir().unwrap();
    let cwd = directory.path();
    fs::create_dir(cwd.join("lib")).unwrap();
    fs::write(cwd.join("lib/server.js"), b"console.log(1)").unwrap();
    fs::write(cwd.join("other.js"), b"console.log(2)").unwrap();
    let executable = Path::new("/bin/sh");
    let shell = LaunchFile::digest(executable, 256 << 20).unwrap();
    let script = LaunchFile::digest(&cwd.join("./lib/server.js"), 1024).unwrap();
    let other = LaunchFile::digest(&cwd.join("other.js"), 1024).unwrap();
    let check = |files: &[LaunchFile], executable: &Path, args: &[&str]| {
        let args = args.iter().map(OsString::from).collect::<Vec<_>>();
        check_launch(files, executable, &args, cwd)
    };

    assert_eq!(check(&[], executable, &[]), Ok(()));
    assert_eq!(check(slice::from_ref(&shell), executable, &[]), Ok(()));
    // An argument names a file relative to the working directory, with or
    // without `./`, or by its absolute path.
    let files = [shell.clone(), script.clone()];
    for args in [
        &["lib/server.js"][..],
        &["-e", "./lib/server.js"],
        &[cwd.join("lib/server.js").to_str().unwrap()],
    ] {
        assert_eq!(check(&files, executable, args), Ok(()), "{args:?}");
    }

    assert_eq!(
        check(slice::from_ref(&shell), Path::new("/bin/bash"), &[]),
        Err("the first verified file must be the executable")
    );
    // A file the arguments do not name could change without the check
    // noticing, so it is refused.
    let error = Err("each later verified file must be an argument joined to the working directory");
    assert_eq!(check(&files, executable, &[]), error);
    assert_eq!(check(&files, executable, &["server.js"]), error);
    assert_eq!(
        check(&[shell.clone(), other], executable, &["lib/server.js"]),
        error
    );
    assert_eq!(
        check(&[shell.clone(), shell.clone()], executable, &["sh"]),
        error
    );

    let relative = LaunchFile {
        path: "sh".into(),
        ..shell.clone()
    };
    assert_eq!(
        check(&[relative], Path::new("sh"), &[]),
        Err("verified files must have absolute paths")
    );
    let mut relative = shell;
    relative.identity.path = "sh".into();
    assert_eq!(
        check(&[relative], executable, &[]),
        Err("verified files must have absolute paths")
    );
}

#[test]
fn hashing_refuses_large_files_and_other_file_types() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server");
    fs::write(&path, [7; 4096]).unwrap();
    let canonical = fs::canonicalize(&path).unwrap();
    assert_eq!(
        digest_file(&path, 4095),
        Err(LaunchCheckError::TooLarge(canonical.clone()))
    );
    assert_eq!(digest_file(&path, 4096).unwrap().size, 4096);
    assert_eq!(
        digest_file(&path, 4095).unwrap_err().to_string(),
        format!("{} is too large to verify", canonical.display())
    );
    assert_eq!(
        digest_file(directory.path(), u64::MAX),
        Err(LaunchCheckError::NotRegular(
            fs::canonicalize(directory.path()).unwrap()
        ))
    );
    let missing = directory.path().join("missing");
    assert_eq!(
        digest_file(&missing, u64::MAX),
        Err(LaunchCheckError::Unreadable {
            path: missing,
            kind: io::ErrorKind::NotFound
        })
    );
}

#[test]
fn a_file_of_another_length_is_not_its_identity() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server");
    fs::write(&path, b"abc").unwrap();
    let file = File::open(&path).unwrap();
    assert_eq!(hash(&file, 4).unwrap(), None);
    let file = File::open(&path).unwrap();
    assert_eq!(hash(&file, 2).unwrap(), None);
    let file = File::open(&path).unwrap();
    assert_eq!(hash(&file, 3).unwrap(), Some(Sha256::digest(b"abc").into()));
}
