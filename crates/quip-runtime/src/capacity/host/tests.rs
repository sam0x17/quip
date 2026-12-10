use super::{linux::CgroupLimit, *};
use crate::capacity::fingerprint;
use std::{cell::RefCell, fs, path::Path};

const GPU: &str = "Model: \t\t NVIDIA GeForce RTX 4090\nIRQ:   \t\t 202\n\
                   GPU UUID: \t GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192\n\
                   Video BIOS: \t 95.02.18.00.e0\nBus Type: \t PCIe\n\
                   Bus Location: \t 0000:01:00.0\nDevice Minor: \t 0\n\
                   GPU Firmware: \t 595.91.07\n";
const UUID_LINE: &str = "GPU UUID: \t GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192\n";
const DRIVER: &str = "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  595.91.07  \
                      Release Build  (dvs-builder@U22-I3-B08-02-2)  Wed Jul 29 03:01:16 UTC \
                      2026\nGCC version:  gcc version 15.2.0 (Ubuntu 15.2.0-16ubuntu1)\n";
const MEMINFO: &str = "MemTotal:       65520244 kB\nMemFree:        1 kB\n";
const CPUINFO: &str = "processor\t: 0\nmodel name\t: AMD Ryzen 9 7950X 16-Core Processor\n";
/// The v2 digests C1 recorded for these sources. A change here invalidates
/// every receipt; bump the schema name with it.
const LINUX_V2: &str = "sha256:c2333b079900318cecfee2d97168c13ff0c4e4903d300b49bc581beef1c5a32d";
const MAC_V2: &str = "sha256:326ec2a64fcb4111931a44c0f545a577c61422b69111ada4dbeb5b006ba3f29f";

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A fake `/proc` with the qualification host's files.
fn linux_root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "proc/meminfo", MEMINFO);
    write(root.path(), "proc/cpuinfo", CPUINFO);
    write(
        root.path(),
        "proc/driver/nvidia/gpus/0000:01:00.0/information",
        GPU,
    );
    write(root.path(), "proc/driver/nvidia/version", DRIVER);
    root
}

fn linux(facts: LinuxFacts) -> HostFacts {
    HostFacts {
        os: "linux".into(),
        arch: "x86_64".into(),
        platform: PlatformFacts::Linux(facts),
    }
}

fn never_open(_: u32) -> bool {
    unreachable!("an initialized GPU is never opened")
}

fn m5_max() -> MacSysctls {
    MacSysctls {
        model: Some("Mac17,6".into()),
        chip: Some("Apple M5 Max".into()),
        memory_bytes: Some("137438953472".into()),
        os_version: Some("27.2.1".into()),
        wired_limit_mb: Some("0".into()),
        translated: Some("0".into()),
    }
}

fn mac(sysctls: &MacSysctls) -> HostFacts {
    HostFacts {
        os: "macos".into(),
        arch: "aarch64".into(),
        platform: PlatformFacts::Mac(MacFacts::from_sysctls(sysctls)),
    }
}

fn named(facts: &[HostFact]) -> Vec<(&str, &str)> {
    facts
        .iter()
        .map(|fact| (fact.name.as_str(), fact.value.as_str()))
        .collect()
}

#[test]
fn linux_facts_from_proc_keep_the_v2_golden_digest() {
    let root = linux_root();
    let facts = linux(LinuxRoot::at(root.path()).facts_with(never_open));
    let fingerprint_facts = facts.fingerprint_facts();
    assert_eq!(
        named(&fingerprint_facts),
        [
            ("os", "linux"),
            ("arch", "x86_64"),
            ("memory_gib", "63"),
            ("cpu", "AMD Ryzen 9 7950X 16-Core Processor"),
            ("gpu.0.model", "NVIDIA GeForce RTX 4090"),
            ("gpu.0.uuid", "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192"),
            ("driver", "595.91.07"),
        ]
    );
    assert_eq!(fingerprint(&fingerprint_facts), LINUX_V2);
}

#[test]
fn mac_facts_from_sysctl_keep_the_v2_golden_digest() {
    let facts = mac(&m5_max()).fingerprint_facts();
    assert_eq!(
        named(&facts),
        [
            ("os", "macos"),
            ("arch", "aarch64"),
            ("hw.model", "Mac17,6"),
            ("machdep.cpu.brand_string", "Apple M5 Max"),
            ("hw.memsize", "137438953472"),
            ("macos_major", "27"),
            ("iogpu.wired_limit_mb", "0"),
        ]
    );
    assert_eq!(fingerprint(&facts), MAC_V2);
    // Rosetta is an eligibility fact, not a host fact.
    let translated = MacSysctls {
        translated: Some("1".into()),
        ..m5_max()
    };
    assert_eq!(fingerprint(&mac(&translated).fingerprint_facts()), MAC_V2);
    // A point release keeps the fingerprint; a major release or a changed
    // wired limit changes it.
    let point = MacSysctls {
        os_version: Some("27.3".into()),
        ..m5_max()
    };
    assert_eq!(fingerprint(&mac(&point).fingerprint_facts()), MAC_V2);
    for changed in [
        MacSysctls {
            os_version: Some("28.0".into()),
            ..m5_max()
        },
        MacSysctls {
            wired_limit_mb: Some("110000".into()),
            ..m5_max()
        },
        MacSysctls {
            wired_limit_mb: None,
            ..m5_max()
        },
    ] {
        assert_ne!(fingerprint(&mac(&changed).fingerprint_facts()), MAC_V2);
    }
}

#[test]
fn cgroup_limits_are_read_per_process_and_stay_out_of_the_host_facts() {
    let root = linux_root();
    let base = root.path();
    let without_cgroups = linux(LinuxRoot::at(base).facts_with(never_open));
    // The doctor runs in the terminal's session scope; the daemon in its
    // service, whose unit sets a memory limit, under a user manager with a
    // tighter one.
    let user = "sys/fs/cgroup/user.slice/user-1000.slice";
    let service = format!("{user}/user@1000.service/app.slice/quip.service");
    write(
        base,
        "proc/100/cgroup",
        "0::/user.slice/user-1000.slice/session-2.scope\n",
    );
    write(
        base,
        "proc/200/cgroup",
        "12:memory:/ignored-v1-hierarchy\n0::/user.slice/user-1000.slice/user@1000.service/\
         app.slice/quip.service\n",
    );
    // As the daemon's own `/proc/self` would read.
    write(
        base,
        "proc/self/cgroup",
        "0::/user.slice/user-1000.slice/user@1000.service/app.slice/quip.service\n",
    );
    write(base, &format!("{service}/memory.max"), "68719476736\n");
    write(base, &format!("{service}/memory.high"), "max\n");
    write(base, &format!("{service}/memory.swap.max"), "0\n");
    write(base, &format!("{service}/memory.current"), "1048576\n");
    write(
        base,
        &format!("{user}/user@1000.service/memory.max"),
        "34359738368\n",
    );
    write(base, &format!("{user}/memory.max"), "max\n");
    write(
        base,
        &format!("{user}/session-2.scope/memory.current"),
        "4096\n",
    );

    // The limit files change no host fact. `two_processes_detect_the_same_host_facts`
    // checks the facts across processes.
    let proc = LinuxRoot::at(base);
    let with_cgroups = linux(proc.facts_with(never_open));
    assert_eq!(with_cgroups, without_cgroups);
    assert_eq!(fingerprint(&with_cgroups.fingerprint_facts()), LINUX_V2);

    // The limits are per process and stay budget inputs.
    let daemon_limits = proc.cgroup_memory(200).unwrap();
    assert_eq!(
        daemon_limits.path,
        "/user.slice/user-1000.slice/user@1000.service/app.slice/quip.service"
    );
    assert_eq!(daemon_limits.max, Some(CgroupLimit::Bytes(34_359_738_368)));
    assert_eq!(daemon_limits.high, Some(CgroupLimit::Unlimited));
    assert_eq!(daemon_limits.swap_max, Some(CgroupLimit::Bytes(0)));
    assert_eq!(daemon_limits.current_bytes, Some(1_048_576));
    let doctor_limits = proc.cgroup_memory(100).unwrap();
    assert_eq!(doctor_limits.max, Some(CgroupLimit::Unlimited));
    assert_eq!(doctor_limits.high, None);
    assert_eq!(doctor_limits.current_bytes, Some(4096));
    assert!(proc.cgroup_memory(300).is_err());
}

#[test]
fn gpus_sort_by_uuid_and_unreadable_sources_are_omitted() {
    let root = tempfile::tempdir().unwrap();
    let second = GPU
        .replace("RTX 4090", "RTX 6000 Ada Generation")
        .replace("GPU-0b3c", "GPU-0000");
    write(root.path(), "proc/cpuinfo", "vendor_id: x\n");
    write(root.path(), "proc/meminfo", "MemTotal: 64 GB\n");
    write(root.path(), "proc/driver/nvidia/gpus/a/information", GPU);
    write(
        root.path(),
        "proc/driver/nvidia/gpus/b/information",
        &second,
    );
    write(
        root.path(),
        "proc/driver/nvidia/gpus/c/information",
        "Model: \nIRQ: 1\n",
    );
    write(
        root.path(),
        "proc/driver/nvidia/version",
        "NVRM version: unparsable\n",
    );
    let facts = linux(LinuxRoot::at(root.path()).facts_with(never_open)).fingerprint_facts();
    assert_eq!(
        named(&facts)[2..],
        [
            ("gpu.0.model", "NVIDIA GeForce RTX 6000 Ada Generation"),
            ("gpu.0.uuid", "GPU-000056a1-8d2e-4f7a-9c11-2e5d6f708192"),
            ("gpu.1.model", "NVIDIA GeForce RTX 4090"),
            ("gpu.1.uuid", "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192"),
        ]
    );
    assert_eq!(
        linux(LinuxFacts::default()).fingerprint_facts().len(),
        2,
        "only the platform remains"
    );
}

#[test]
fn a_gpu_the_driver_has_not_initialized_has_no_uuid_fact() {
    // The open kernel module leaves the line out until the first open of
    // the GPU; older closed drivers print a placeholder.
    for information in [
        GPU.replace(UUID_LINE, ""),
        GPU.replace(
            "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192",
            "GPU-????????-????-????-????-????????????",
        ),
    ] {
        let root = linux_root();
        write(
            root.path(),
            "proc/driver/nvidia/gpus/0000:01:00.0/information",
            &information,
        );
        let facts = linux(LinuxRoot::at(root.path()).facts_with(|_| false)).fingerprint_facts();
        let names: Vec<&str> = facts.iter().map(|fact| fact.name.as_str()).collect();
        assert_eq!(
            names,
            ["os", "arch", "memory_gib", "cpu", "gpu.0.model", "driver"]
        );
        assert_ne!(fingerprint(&facts), LINUX_V2);
    }
}

#[test]
fn a_gpu_listed_without_a_uuid_is_opened_once_and_read_again() {
    let root = linux_root();
    let gpus = "proc/driver/nvidia/gpus";
    let second = GPU
        .replace("GPU-0b3c", "GPU-0000")
        .replace("Device Minor: \t 0", "Device Minor: \t 1");
    write(
        root.path(),
        &format!("{gpus}/0000:01:00.0/information"),
        &GPU.replace(UUID_LINE, ""),
    );
    write(
        root.path(),
        &format!("{gpus}/0000:02:00.0/information"),
        &second,
    );
    // The fake driver caches the UUID when the GPU is opened.
    let opened = RefCell::new(Vec::new());
    let proc = LinuxRoot::at(root.path());
    let facts = proc.facts_with(|minor| {
        opened.borrow_mut().push(minor);
        write(
            root.path(),
            &format!("{gpus}/0000:01:00.0/information"),
            GPU,
        );
        true
    });
    assert_eq!(*opened.borrow(), [0]);
    let mut uuids: Vec<_> = facts
        .gpus
        .iter()
        .filter_map(|gpu| gpu.uuid.clone())
        .collect();
    uuids.sort();
    assert_eq!(
        uuids,
        [
            "GPU-000056a1-8d2e-4f7a-9c11-2e5d6f708192",
            "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192",
        ]
    );

    // A GPU that cannot be opened, or names no device, keeps the file as
    // read, and an initialized GPU is never opened.
    write(
        root.path(),
        &format!("{gpus}/0000:01:00.0/information"),
        &GPU.replace(UUID_LINE, ""),
    );
    write(
        root.path(),
        &format!("{gpus}/0000:03:00.0/information"),
        &GPU.replace(UUID_LINE, "")
            .replace("Device Minor: \t 0\n", ""),
    );
    opened.borrow_mut().clear();
    let facts = proc.facts_with(|minor| {
        opened.borrow_mut().push(minor);
        false
    });
    assert_eq!(*opened.borrow(), [0]);
    assert_eq!(facts.gpus.len(), 3);
    assert_eq!(
        facts.gpus.iter().filter(|gpu| gpu.uuid.is_some()).count(),
        1
    );
    let empty = tempfile::tempdir().unwrap();
    assert!(
        LinuxRoot::at(empty.path())
            .facts_with(never_open)
            .gpus
            .is_empty()
    );
}

/// The test's own path, which the second process runs.
const SECOND_PROCESS: &str = "capacity::host::tests::two_processes_detect_the_same_host_facts";
/// Where the second process writes the facts it detected.
const FACTS_FILE: &str = "QUIP_TEST_HOST_FACTS_FILE";

#[test]
fn two_processes_detect_the_same_host_facts() {
    // `quip doctor` and the daemon detect the facts in separate processes,
    // with different working directories, environments and, on Linux,
    // cgroups. A per-process input in the facts would make every receipt
    // stale from one of them.
    let facts = HostFacts::detect().fingerprint_facts();
    if let Some(path) = std::env::var_os(FACTS_FILE) {
        fs::write(path, serde_json::to_vec(&facts).unwrap()).unwrap();
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("facts.json");
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", SECOND_PROCESS, "--test-threads=1"])
        .env_clear()
        .env(FACTS_FILE, &output)
        .current_dir(directory.path())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "{}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    let theirs: Vec<HostFact> = serde_json::from_slice(&fs::read(&output).unwrap()).unwrap();
    assert_eq!(theirs, facts);
    assert_eq!(fingerprint(&theirs), fingerprint(&facts));
}

#[test]
fn this_host_detects_its_platform() {
    let facts = HostFacts::detect();
    assert_eq!(facts.os, std::env::consts::OS);
    assert_eq!(facts, *HostFacts::current());
    if cfg!(target_os = "macos") {
        let mac = facts.mac().expect("Mac facts");
        assert!(mac.memory_bytes.is_some_and(|bytes| bytes >= 1 << 30));
        assert!(mac.macos_major().is_some());
    } else if cfg!(target_os = "linux") {
        assert!(
            facts
                .linux()
                .expect("Linux facts")
                .memory_total_kib
                .is_some()
        );
    }
}
