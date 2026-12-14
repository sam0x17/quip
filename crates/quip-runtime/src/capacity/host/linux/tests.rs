use super::*;
use crate::capacity::host::command::tests::script;
use std::fs;

/// The residency, asked again while another test's fork still holds the
/// freshly written script open for writing, which fails the run.
fn settled(fincore: &Fincore, file: &Path) -> Residency {
    for _ in 0..50 {
        match fincore.residency(file) {
            Residency::Unknown(ResidencyUnknown::Failed) => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            residency => return residency,
        }
    }
    fincore.residency(file)
}

#[test]
fn meminfo_reads_memory_and_swap_in_kibibytes() {
    let text = "MemTotal:       65520244 kB\nMemFree:         1048576 kB\n\
                MemAvailable:   41234567 kB\nBuffers:          123 kB\n\
                SwapCached:          0 kB\nSwapTotal:       8388604 kB\n\
                SwapFree:        3355440 kB\n";
    assert_eq!(
        MemInfo::parse(text),
        MemInfo {
            total_kib: Some(65_520_244),
            available_kib: Some(41_234_567),
            swap_total_kib: Some(8_388_604),
            swap_free_kib: Some(3_355_440),
        }
    );
    // Another unit, a missing field, a prefix of another field's name and
    // trailing text are not read.
    let odd = MemInfo::parse("MemTotal: 64 GB\nMemAvailableX: 5 kB\nSwapTotal: 1 kB extra\n");
    assert_eq!(odd, MemInfo::default());
}

#[test]
fn pressure_lines_give_stall_averages_and_totals() {
    let memory = "some avg10=1.25 avg60=0.40 avg300=0.08 total=1234567\n\
                  full avg10=0.50 avg60=0.10 avg300=0.00 total=7654\n";
    assert_eq!(
        Pressure::parse(memory),
        Some(Pressure {
            some: PressureLine {
                avg10: 1.25,
                avg60: 0.40,
                avg300: 0.08,
                total_us: 1_234_567,
            },
            full: Some(PressureLine {
                avg10: 0.50,
                avg60: 0.10,
                avg300: 0.0,
                total_us: 7_654,
            }),
        })
    );
    // Older kernels omit `full` for some resources, and later ones may add
    // fields.
    let some_only =
        Pressure::parse("some avg10=0.00 avg60=0.00 avg300=0.00 total=0 new=1\n").unwrap();
    assert_eq!(some_only.full, None);
    for invalid in [
        "",
        "full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        "some avg10=0.00 avg60=0.00 total=0\n",
        "some avg10=101.00 avg60=0.00 avg300=0.00 total=0\n",
        "some avg10=-1 avg60=0.00 avg300=0.00 total=0\n",
        "some avg10 avg60=0.00 avg300=0.00 total=0\n",
    ] {
        assert_eq!(Pressure::parse(invalid), None, "{invalid:?}");
    }
    // A `full` line that does not parse is unknown, not a failure.
    let broken_full =
        Pressure::parse("some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=x\n").unwrap();
    assert_eq!(broken_full.full, None);
}

#[test]
fn cgroup_files_read_max_and_numeric_limits() {
    assert_eq!(CgroupLimit::parse("max\n"), Some(CgroupLimit::Unlimited));
    assert_eq!(
        CgroupLimit::parse("68719476736\n"),
        Some(CgroupLimit::Bytes(68_719_476_736))
    );
    assert_eq!(CgroupLimit::parse("0"), Some(CgroupLimit::Bytes(0)));
    assert_eq!(CgroupLimit::parse("-1"), None);
    assert_eq!(CgroupLimit::parse(""), None);
    assert_eq!(
        CgroupLimit::Bytes(5).min(CgroupLimit::Unlimited),
        CgroupLimit::Bytes(5)
    );
    assert_eq!(
        cgroup_path("0::/user.slice/user-1000.slice/user@1000.service/app.slice/quip.service\n")
            .as_deref(),
        Some("/user.slice/user-1000.slice/user@1000.service/app.slice/quip.service")
    );
    assert_eq!(cgroup_path("0::/\n").as_deref(), Some("/"));
    for invalid in ["", "1:name=systemd:/x\n", "0::relative\n", "0::/a/../etc\n"] {
        assert_eq!(cgroup_path(invalid), None, "{invalid:?}");
    }
    // The root cgroup has no limit files.
    let root = tempfile::tempdir().unwrap();
    let memory = CgroupMemory::read(root.path(), "/");
    assert_eq!(
        (
            memory.max,
            memory.high,
            memory.swap_max,
            memory.current_bytes
        ),
        (None, None, None, None)
    );
}

#[test]
fn a_container_limit_at_the_cgroup_namespace_root_caps_its_processes() {
    // Docker, LXC, systemd-nspawn and Kubernetes give a container its own
    // cgroup namespace: its processes read as `/` or below, and the
    // container's limit is in the files at the root of the mounted tree.
    let root = tempfile::tempdir().unwrap();
    let base = root.path();
    let write = |path: &str, text: &str| {
        let path = base.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write("proc/1/cgroup", "0::/\n");
    write("proc/2/cgroup", "0::/inner\n");
    write("sys/fs/cgroup/memory.max", "536870912\n");
    write("sys/fs/cgroup/memory.high", "max\n");
    write("sys/fs/cgroup/memory.swap.max", "0\n");
    write("sys/fs/cgroup/memory.current", "4096\n");
    write("sys/fs/cgroup/inner/memory.max", "max\n");
    write("sys/fs/cgroup/inner/memory.current", "1024\n");
    let linux = LinuxRoot::at(base);
    assert_eq!(
        linux.cgroup_memory(1).unwrap(),
        CgroupMemory {
            path: "/".into(),
            max: Some(CgroupLimit::Bytes(536_870_912)),
            high: Some(CgroupLimit::Unlimited),
            swap_max: Some(CgroupLimit::Bytes(0)),
            current_bytes: Some(4096),
        }
    );
    // An inner cgroup without its own limit is still capped by the root's.
    assert_eq!(
        linux.cgroup_memory(2).unwrap(),
        CgroupMemory {
            path: "/inner".into(),
            max: Some(CgroupLimit::Bytes(536_870_912)),
            high: Some(CgroupLimit::Unlimited),
            swap_max: Some(CgroupLimit::Bytes(0)),
            current_bytes: Some(1024),
        }
    );
}

#[test]
fn cgroup_headroom_counts_siblings_at_the_level_that_limits_them() {
    use CgroupLimit::{Bytes, Unlimited};
    let tmp = tempfile::tempdir().unwrap();
    let linux = LinuxRoot::at(tmp.path());
    let membership = tmp.path().join("proc/1/cgroup");
    fs::create_dir_all(membership.parent().unwrap()).unwrap();
    let root = tmp.path().join("sys/fs/cgroup");
    let parent = root.join("users");
    let leaf = parent.join("worker");
    fs::create_dir_all(&leaf).unwrap();
    fs::write(&membership, "0::/users/worker\n").unwrap();
    assert_eq!(linux.cgroup_headroom(1).unwrap(), Unlimited);
    let write = |dir: &Path, max: &str, high: &str, used: &str| {
        fs::write(dir.join("memory.max"), max).unwrap();
        fs::write(dir.join("memory.high"), high).unwrap();
        fs::write(dir.join("memory.current"), used).unwrap();
    };
    write(&leaf, "64", "max", "5");
    write(&parent, "120", "90", "87");
    write(&root, "300", "max", "292");
    assert_eq!(linux.cgroup_headroom(1).unwrap(), Bytes(3));
    write(&parent, "max", "max", "75");
    assert_eq!(linux.cgroup_headroom(1).unwrap(), Bytes(8));
    write(&root, "max", "max", "100");
    assert_eq!(linux.cgroup_headroom(1).unwrap(), Bytes(59));
    write(&leaf, "64", "4", "5");
    assert_eq!(linux.cgroup_headroom(1).unwrap(), Bytes(0));
    fs::write(&membership, "1:name=systemd:/users/worker\n").unwrap();
    assert_eq!(linux.cgroup_headroom(1).unwrap(), Unlimited);
}

#[test]
fn a_legacy_memory_controller_never_grants_unlimited_headroom() {
    let tmp = tempfile::tempdir().unwrap();
    let linux = LinuxRoot::at(tmp.path());
    let membership = tmp.path().join("proc/1/cgroup");
    fs::create_dir_all(membership.parent().unwrap()).unwrap();
    let root = tmp.path().join("sys/fs/cgroup");
    fs::create_dir_all(&root).unwrap();
    for text in [
        "5:memory:/jobs\n",
        "5:cpu,memory,cpuset:/jobs\n0::/\n",
        "0::/\n5:memory,cpu:/jobs\n",
    ] {
        fs::write(&membership, text).unwrap();
        assert_eq!(
            linux.cgroup_headroom(1).unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
    }
    for text in ["", "0::/\n0::/jobs\n", "0::/\n5:memory\n", "1::/jobs\n"] {
        fs::write(&membership, text).unwrap();
        assert!(linux.cgroup_headroom(1).is_err());
    }
    // Neither a named hierarchy nor a path component owns the controller.
    fs::write(&membership, "5:name=memory:/jobs:memory\n0::/\n").unwrap();
    fs::write(root.join("memory.max"), "64").unwrap();
    fs::write(root.join("memory.high"), "max").unwrap();
    fs::write(root.join("memory.current"), "5").unwrap();
    assert_eq!(linux.cgroup_headroom(1).unwrap(), CgroupLimit::Bytes(59));
}

#[test]
fn a_visible_limit_needs_its_own_valid_usage_counter() {
    let tmp = tempfile::tempdir().unwrap();
    let linux = LinuxRoot::at(tmp.path());
    let membership = tmp.path().join("proc/1/cgroup");
    fs::create_dir_all(membership.parent().unwrap()).unwrap();
    fs::write(&membership, "0::/worker\n").unwrap();
    let root = tmp.path().join("sys/fs/cgroup");
    fs::create_dir_all(root.join("worker")).unwrap();
    fs::write(root.join("memory.max"), "100").unwrap();
    fs::write(root.join("memory.high"), "max").unwrap();
    assert!(linux.cgroup_headroom(1).is_err());
    for invalid in ["", "max", "-1", "18446744073709551616"] {
        fs::write(root.join("memory.current"), invalid).unwrap();
        assert!(linux.cgroup_headroom(1).is_err());
    }
    fs::write(root.join("memory.current"), "17").unwrap();
    assert_eq!(linux.cgroup_headroom(1).unwrap(), CgroupLimit::Bytes(83));
    fs::write(root.join("memory.high"), "broken").unwrap();
    assert!(linux.cgroup_headroom(1).is_err());
    fs::remove_file(root.join("memory.high")).unwrap();
    assert!(linux.cgroup_headroom(1).is_err());
    fs::write(&membership, "0::/../elsewhere\n").unwrap();
    assert!(linux.cgroup_headroom(1).is_err());
}

#[test]
fn vmstat_reads_swap_in_and_out_pages() {
    let text = "nr_free_pages 123\npswpin 4567\npswpout 891011\npswpin_extra 1\n";
    assert_eq!(
        VmStat::parse(text),
        Some(VmStat {
            pswpin: 4_567,
            pswpout: 891_011,
        })
    );
    assert_eq!(VmStat::parse("pswpin 1\n"), None);
    assert_eq!(VmStat::parse("pswpin x\npswpout 1\n"), None);
}

#[test]
fn process_io_reads_storage_bytes() {
    let text = "rchar: 18535829504\nwchar: 1024\nsyscr: 90210\nsyscw: 12\n\
                read_bytes: 18534510592\nwrite_bytes: 4096\ncancelled_write_bytes: 0\n";
    assert_eq!(
        ProcessIo::parse(text),
        Some(ProcessIo {
            read_bytes: 18_534_510_592,
            rchar: Some(18_535_829_504),
            write_bytes: Some(4_096),
        })
    );
    assert_eq!(
        ProcessIo::parse("read_bytes: 0\n"),
        Some(ProcessIo {
            read_bytes: 0,
            rchar: None,
            write_bytes: None,
        })
    );
    assert_eq!(ProcessIo::parse("rchar: 1\n"), None);
    assert_eq!(ProcessIo::parse("read_bytes: lots\n"), None);
}

#[test]
fn process_stat_reads_state_group_and_start_time_after_the_command_name() {
    // The command name holds spaces and parentheses.
    let line = "48213 (llama (worker) 1) S 48200 48200 48200 0 -1 4194560 1 0 0 0 7 3 0 0 \
                39 19 12 0 98765432 25165824000 1024 18446744073709551615";
    assert_eq!(
        ProcessStat::parse(line),
        Some(ProcessStat {
            state: 'S',
            process_group: 48_200,
            start_time: 98_765_432,
        })
    );
    let zombie = ProcessStat::parse(&line.replace(") S ", ") Z ")).unwrap();
    assert!(zombie.is_zombie());
    assert!(!ProcessStat::parse(line).unwrap().is_zombie());
    for invalid in [
        "",
        "48213 llama S 1 2 3",
        "48213 (llama) S 48200 x 48200",
        "48213 (llama) SS 48200 48200 48200 0 -1 4194560 1 0 0 0 7 3 0 0 39 19 12 0 1",
        // Too few fields for the start time.
        "48213 (llama) S 48200 48200 48200 0 -1 4194560 1 0 0 0 7 3 0 0 39 19 12 0",
    ] {
        assert_eq!(ProcessStat::parse(invalid), None, "{invalid:?}");
    }
}

#[test]
fn process_status_reads_file_backed_and_anonymous_resident_memory() {
    let text = "Name:\tllama-server\nVmRSS:\t 16862404 kB\nRssAnon:\t  390484 kB\n\
                RssFile:\t16471920 kB\nRssShmem:\t       0 kB\n";
    let memory = ProcessMemory::parse(text);
    assert_eq!(
        memory,
        ProcessMemory {
            rss_file_bytes: Some(16_471_920 * 1024),
            rss_anon_bytes: Some(390_484 * 1024),
        }
    );
    assert_eq!(memory.resident_bytes(), Some(16_862_404 * 1024));
    let odd = ProcessMemory::parse("RssFile: 12 MB\nRssAnonX: 1 kB\n");
    assert_eq!(odd, ProcessMemory::default());
    assert_eq!(odd.resident_bytes(), None);
}

#[test]
fn proc_readers_follow_the_root() {
    let root = tempfile::tempdir().unwrap();
    let proc = root.path().join("proc");
    fs::create_dir_all(proc.join("pressure")).unwrap();
    fs::create_dir_all(proc.join("4242")).unwrap();
    fs::write(proc.join("meminfo"), "MemAvailable: 2097152 kB\n").unwrap();
    fs::write(
        proc.join("pressure/io"),
        "some avg10=2.00 avg60=1.00 avg300=0.50 total=99\n",
    )
    .unwrap();
    fs::write(proc.join("vmstat"), "pswpin 1\npswpout 2\n").unwrap();
    fs::write(proc.join("4242/io"), "read_bytes: 7\n").unwrap();
    fs::write(
        proc.join("4242/stat"),
        "4242 (python3) R 1 4240 4240 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 777 0 0\n",
    )
    .unwrap();
    fs::write(proc.join("4242/status"), "RssFile:\t 2048 kB\n").unwrap();
    fs::write(proc.join("4242/comm"), "python3\u{7}\n").unwrap();
    let linux = LinuxRoot::at(root.path());
    assert_eq!(linux.meminfo().unwrap().available_kib, Some(2_097_152));
    assert_eq!(
        linux.pressure(PressureResource::Io).unwrap().some.total_us,
        99
    );
    // A kernel without pressure stall information has no file.
    assert_eq!(
        linux.pressure(PressureResource::Memory).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(linux.vmstat().unwrap().pswpout, 2);
    assert_eq!(linux.process_io(4242).unwrap().read_bytes, 7);
    let stat = linux.process_stat(4242).unwrap();
    assert_eq!((stat.process_group, stat.start_time), (4_240, 777));
    assert_eq!(
        linux.process_memory(4242).unwrap().rss_file_bytes,
        Some(2_097_152)
    );
    assert_eq!(linux.process_name(4242).as_deref(), Some("python3?"));
    assert_eq!(
        linux.process_stat(4243).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(linux.process_name(4243), None);
    fs::write(proc.join("vmstat"), "pswpin 1\n").unwrap();
    assert_eq!(
        linux.vmstat().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(LinuxRoot::system(), LinuxRoot::at(Path::new("/")));
}

#[test]
fn fincore_output_is_one_byte_count() {
    assert_eq!(parse_fincore("18534510592\n"), Some(18_534_510_592));
    assert_eq!(parse_fincore("0"), Some(0));
    for unparsable in ["", "\n", "17.3G\n", "1\n2\n", "-1\n", "RES\n42\n"] {
        assert_eq!(parse_fincore(unparsable), None, "{unparsable:?}");
    }
}

#[test]
fn fincore_residency_is_present_absent_or_unparsable() {
    let root = tempfile::tempdir().unwrap();
    let weights = root.path().join("model with spaces.gguf");
    fs::write(&weights, b"GGUF").unwrap();
    let log = root.path().join("arguments");
    let present = Fincore::new(script(
        root.path(),
        "fincore",
        &format!(
            "printf '%s|' \"$@\" > '{}'\necho 18534510592\n",
            log.display()
        ),
    ));
    assert_eq!(
        settled(&present, &weights),
        Residency::Resident(18_534_510_592)
    );
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        format!(
            "--bytes|--noheadings|--raw|--output|RES|--|{}|",
            weights.display()
        )
    );
    let absent = Fincore::new(root.path().join("no-fincore"));
    assert_eq!(
        absent.residency(&weights),
        Residency::Unknown(ResidencyUnknown::NoTool)
    );
    let unparsable = Fincore::new(script(root.path(), "human", "echo 17.3G\n"));
    assert_eq!(
        settled(&unparsable, &weights),
        Residency::Unknown(ResidencyUnknown::Unparsable)
    );
    let failing = Fincore::new(script(root.path(), "failing", "exit 1\n"));
    assert_eq!(
        failing.residency(&weights),
        Residency::Unknown(ResidencyUnknown::Failed)
    );
    assert_eq!(Fincore::system(), Fincore::new(FINCORE));
}

#[cfg(target_os = "linux")]
#[test]
fn this_hosts_own_files_parse() {
    let linux = LinuxRoot::system();
    let memory = linux.meminfo().unwrap();
    assert!(
        memory.total_kib.is_some() && memory.available_kib.is_some(),
        "{memory:?}"
    );
    linux.vmstat().unwrap();
    let pid = std::process::id();
    linux.process_io(pid).unwrap();
    let stat = linux.process_stat(pid).unwrap();
    // The process's line has its main thread's state, which sleeps while
    // the harness runs this test on another thread.
    assert!(matches!(stat.state, 'R' | 'S'), "{stat:?}");
    assert!(stat.process_group > 0 && stat.start_time > 0, "{stat:?}");
    let resident = linux.process_memory(pid).unwrap();
    assert!(resident.resident_bytes().is_some(), "{resident:?}");
    assert!(linux.process_name(pid).is_some());
    let cgroup = linux.cgroup_memory(pid).unwrap();
    assert!(cgroup.path.starts_with('/'), "{cgroup:?}");
    // The host's root cgroup has no `memory.max`. A container's namespace
    // root does, such as `docker run --memory 512m`, and it caps the process.
    let container = fs::read_to_string("/sys/fs/cgroup/memory.max")
        .ok()
        .and_then(|text| CgroupLimit::parse(&text));
    if let Some(CgroupLimit::Bytes(limit)) = container {
        assert!(
            matches!(cgroup.max, Some(CgroupLimit::Bytes(max)) if max <= limit),
            "{cgroup:?} under a {limit}-byte container limit"
        );
    }
    // Kernels without pressure stall information have no file.
    if Path::new("/proc/pressure/memory").exists() {
        linux.pressure(PressureResource::Memory).unwrap();
    }
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("cached");
    fs::write(&file, vec![1; 1 << 20]).unwrap();
    let residency = Fincore::system().residency(&file);
    if Path::new(FINCORE).exists() {
        // Overlay filesystems can report freshly written pages as absent, so
        // only the format is checked.
        assert!(matches!(residency, Residency::Resident(_)), "{residency:?}");
    } else {
        assert_eq!(residency, Residency::Unknown(ResidencyUnknown::NoTool));
    }
}
