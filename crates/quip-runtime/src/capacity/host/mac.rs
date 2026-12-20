//! macOS host facts from sysctl, and a process's memory footprint from
//! `proc_pid_rusage` through `libproc`.
//!
//! The decoders run on every platform so their tests do; only
//! `SystemMac`, the reader, needs macOS. A [`MacReader`] hands over raw
//! values, so a fake one exercises the same decoders. The workspace forbids
//! `unsafe` code, so struct-valued sysctls arrive as bytes and are decoded
//! with bounds checks.

use std::io;

/// The sysctl that holds the share of memory the kernel considers free.
pub const FREE_LEVEL_SYSCTL: &str = "kern.memorystatus_level";
/// The sysctl that holds `struct xsw_usage`.
pub const SWAP_USAGE_SYSCTL: &str = "vm.swapusage";

/// Raw memory readings of a Mac: `proc_pid_rusage` counters and sysctl
/// values. `SystemMac` reads the running Mac; tests substitute fakes.
pub trait MacReader: Send + Sync {
    /// `ri_phys_footprint`, `ri_lifetime_max_phys_footprint` and
    /// `ri_proc_start_abstime` of process `pid`, readable for the user's own
    /// processes.
    fn rusage(&self, pid: u32) -> io::Result<FootprintCounters>;
    /// A sysctl value as text, such as `kern.memorystatus_level`.
    fn sysctl_text(&self, name: &str) -> Option<String>;
    /// A struct-valued sysctl's bytes, such as `vm.swapusage`.
    fn sysctl_bytes(&self, name: &str) -> Option<Vec<u8>>;

    /// Process `pid`'s footprint.
    fn footprint(&self, pid: u32) -> io::Result<ProcessFootprint> {
        let counters = self.rusage(pid)?;
        Ok(ProcessFootprint::from_counters(
            counters.phys_footprint,
            counters.lifetime_max_phys_footprint,
        ))
    }

    /// The share of memory the kernel considers free, the percentage
    /// `memory_pressure -Q` prints.
    fn free_percent(&self) -> Option<u8> {
        parse_free_percent(&self.sysctl_text(FREE_LEVEL_SYSCTL)?)
    }

    /// Swap use now.
    fn swap(&self) -> Option<SwapUsage> {
        SwapUsage::decode(&self.sysctl_bytes(SWAP_USAGE_SYSCTL)?)
    }
}

/// The two `rusage_info_v4` footprint counters, in bytes, and the process's
/// start time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FootprintCounters {
    pub phys_footprint: u64,
    /// 0 when the kernel keeps no lifetime maximum.
    pub lifetime_max_phys_footprint: u64,
    /// When the process started, in Mach absolute time, which tells a
    /// reused PID from the process that had it.
    pub proc_start_abstime: u64,
}

/// `kern.memorystatus_level`: a whole percentage from 0 to 100.
pub fn parse_free_percent(text: &str) -> Option<u8> {
    text.trim().parse().ok().filter(|percent| *percent <= 100)
}

/// This Mac, through `libproc` and the `sysctl` crate.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemMac;

#[cfg(target_os = "macos")]
impl MacReader for SystemMac {
    fn rusage(&self, pid: u32) -> io::Result<FootprintCounters> {
        use libproc::pid_rusage::{RUsageInfoV4, pidrusage};
        let pid = i32::try_from(pid)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid process ID"))?;
        let usage = pidrusage::<RUsageInfoV4>(pid).map_err(io::Error::other)?;
        Ok(FootprintCounters::from(&usage))
    }

    fn sysctl_text(&self, name: &str) -> Option<String> {
        sysctl_string(name)
    }

    fn sysctl_bytes(&self, name: &str) -> Option<Vec<u8>> {
        use sysctl::{CtlValue, Sysctl};
        match sysctl::Ctl::new(name).ok()?.value().ok()? {
            CtlValue::Struct(bytes) | CtlValue::Node(bytes) => Some(bytes),
            _ => None,
        }
    }
}

#[cfg(target_os = "macos")]
impl From<&libproc::pid_rusage::RUsageInfoV4> for FootprintCounters {
    fn from(usage: &libproc::pid_rusage::RUsageInfoV4) -> Self {
        Self {
            phys_footprint: usage.ri_phys_footprint,
            lifetime_max_phys_footprint: usage.ri_lifetime_max_phys_footprint,
            proc_start_abstime: usage.ri_proc_start_abstime,
        }
    }
}

/// Raw sysctl values on a Mac. Absent values are `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MacSysctls {
    /// `hw.model`, such as `Mac17,6`.
    pub model: Option<String>,
    /// `machdep.cpu.brand_string`, such as `Apple M5 Max`.
    pub chip: Option<String>,
    /// `hw.memsize`.
    pub memory_bytes: Option<String>,
    /// `kern.osproductversion`, such as `27.2.1`.
    pub os_version: Option<String>,
    /// `iogpu.wired_limit_mb`: 0 is the OS default, and older systems lack it.
    pub wired_limit_mb: Option<String>,
    /// `sysctl.proc_translated`: 1 when this process runs under Rosetta, 0
    /// when native, absent where Rosetta does not exist.
    pub translated: Option<String>,
}

/// The hardware facts a Mac reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MacFacts {
    pub model: Option<String>,
    pub chip: Option<String>,
    /// Unified memory.
    pub memory_bytes: Option<u64>,
    pub os_version: Option<String>,
    /// A raised GPU wired-memory limit changes what MLX can wire. 0 is the
    /// OS default.
    pub wired_limit_mb: Option<u64>,
    /// This process is an x86_64 build running under Rosetta.
    pub translated: bool,
}

impl MacSysctls {
    /// This Mac's values.
    #[cfg(target_os = "macos")]
    pub fn read() -> Self {
        let read = |name: &str| sysctl_string(name);
        Self {
            model: read("hw.model"),
            chip: read("machdep.cpu.brand_string"),
            memory_bytes: read("hw.memsize"),
            os_version: read("kern.osproductversion"),
            wired_limit_mb: read("iogpu.wired_limit_mb"),
            translated: read("sysctl.proc_translated"),
        }
    }
}

impl MacFacts {
    pub fn from_sysctls(sysctls: &MacSysctls) -> Self {
        let text = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let number = |value: &Option<String>| value.as_deref()?.trim().parse::<u64>().ok();
        Self {
            model: text(&sysctls.model),
            chip: text(&sysctls.chip),
            memory_bytes: number(&sysctls.memory_bytes),
            os_version: text(&sysctls.os_version),
            wired_limit_mb: number(&sysctls.wired_limit_mb),
            translated: number(&sysctls.translated) == Some(1),
        }
    }

    /// The macOS major version, such as 27 for `27.2.1`.
    pub fn macos_major(&self) -> Option<u16> {
        let major = self.os_version.as_deref()?.split('.').next()?;
        major
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| major.parse().ok())
            .flatten()
    }
}

/// Swap use from `vm.swapusage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapUsage {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub used_bytes: u64,
    pub page_size: u32,
    pub encrypted: bool,
}

impl SwapUsage {
    /// The size of `struct xsw_usage`.
    pub const STRUCT_BYTES: usize = 32;

    /// Decode `struct xsw_usage { u64 xsu_total; u64 xsu_avail; u64
    /// xsu_used; u32 xsu_pagesize; boolean_t xsu_encrypted; }` in native byte
    /// order. Fails on a short buffer or inconsistent totals.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let u64_at = |offset: usize| {
            bytes
                .get(offset..offset + 8)
                .and_then(|slice| slice.try_into().ok())
                .map(u64::from_ne_bytes)
        };
        let u32_at = |offset: usize| {
            bytes
                .get(offset..offset + 4)
                .and_then(|slice| slice.try_into().ok())
                .map(u32::from_ne_bytes)
        };
        let usage = Self {
            total_bytes: u64_at(0)?,
            available_bytes: u64_at(8)?,
            used_bytes: u64_at(16)?,
            page_size: u32_at(24)?,
            encrypted: u32_at(28)? != 0,
        };
        (bytes.len() == Self::STRUCT_BYTES
            && usage.used_bytes <= usage.total_bytes
            && usage.available_bytes <= usage.total_bytes)
            .then_some(usage)
    }
}

/// A process's memory footprint, the `phys_footprint` that Activity Monitor
/// and `footprint` report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessFootprint {
    pub current_bytes: u64,
    /// The largest footprint over the process's lifetime, when the kernel
    /// reports one. Without it, a caller samples `current_bytes` instead.
    pub lifetime_max_bytes: Option<u64>,
}

impl ProcessFootprint {
    /// From `ri_phys_footprint` and `ri_lifetime_max_phys_footprint`. A
    /// lifetime maximum of 0 means the kernel does not keep one, and a
    /// maximum below the current footprint is raised to it.
    pub fn from_counters(current_bytes: u64, lifetime_max_bytes: u64) -> Self {
        Self {
            current_bytes,
            lifetime_max_bytes: (lifetime_max_bytes > 0)
                .then_some(lifetime_max_bytes.max(current_bytes)),
        }
    }
}

#[cfg(target_os = "macos")]
fn sysctl_string(name: &str) -> Option<String> {
    use sysctl::Sysctl;
    sysctl::Ctl::new(name)
        .and_then(|ctl| ctl.value_string())
        .ok()
}

/// Give an owned cache a sticky Time Machine exclusion. Callers validate
/// the cache and hold its lease. Only this directory gets the attribute,
/// so replacing it does not exclude unrelated future contents at the path.
pub fn exclude_cache_from_backup(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    if mark_cache(path).is_err() {
        eprintln!("quip: could not exclude a cache from Time Machine");
    }
    #[cfg(not(target_os = "macos"))]
    let _ = path;
}

#[cfg(any(target_os = "macos", test))]
const EXCLUSION: &str = "com.apple.metadata:com_apple_backup_excludeItem";

// The binary property list for the string "com.apple.backupd" written by
// tmutil addexclusion. Apply through the open directory to avoid following
// a replacement link or waiting on the backup service during engine launch.
#[cfg(any(target_os = "macos", test))]
const STICKY: &[u8; 61] = b"bplist00_\x10\x11com.apple.backupd\x08\
    \0\0\0\0\0\0\x01\x01\
    \0\0\0\0\0\0\0\x01\
    \0\0\0\0\0\0\0\0\
    \0\0\0\0\0\0\0\x1c";

/// Skip a full ownership scan on startup if this cache already has its mark.
#[cfg(target_os = "macos")]
pub fn cache_is_excluded(path: &std::path::Path) -> bool {
    let mut value = [0u8; STICKY.len()];
    rustix::fs::lgetxattr(path, EXCLUSION, &mut value[..]) == Ok(value.len()) && &value == STICKY
}

#[cfg(any(target_os = "macos", test))]
fn mark_cache(path: &std::path::Path) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags, XattrFlags, fgetxattr, fsetxattr, open};
    use std::os::unix::fs::MetadataExt;
    let dir = std::fs::File::from(open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?);
    let metadata = dir.metadata()?;
    if metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
        || path.canonicalize()? != path
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut value = [0u8; STICKY.len()];
    if fgetxattr(&dir, EXCLUSION, &mut value[..]) != Ok(value.len()) || &value != STICKY {
        fsetxattr(&dir, EXCLUSION, STICKY, XattrFlags::empty())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn sysctl_values_name_memory_version_wired_limit_and_rosetta() {
        let facts = MacFacts::from_sysctls(&m5_max());
        assert_eq!(
            facts,
            MacFacts {
                model: Some("Mac17,6".into()),
                chip: Some("Apple M5 Max".into()),
                memory_bytes: Some(137_438_953_472),
                os_version: Some("27.2.1".into()),
                wired_limit_mb: Some(0),
                translated: false,
            }
        );
        assert_eq!(facts.macos_major(), Some(27));

        // An older system without the wired limit, under Rosetta.
        let older = MacFacts::from_sysctls(&MacSysctls {
            os_version: Some(" 14.6.1\n".into()),
            wired_limit_mb: None,
            translated: Some("1".into()),
            ..m5_max()
        });
        assert_eq!(older.wired_limit_mb, None);
        assert!(older.translated);
        assert_eq!(older.macos_major(), Some(14));

        // A raised wired limit, an Intel Mac without Rosetta's sysctl, and
        // unreadable values.
        let odd = MacFacts::from_sysctls(&MacSysctls {
            memory_bytes: Some("lots".into()),
            os_version: Some("x.1".into()),
            wired_limit_mb: Some("110000".into()),
            translated: None,
            chip: Some("  ".into()),
            ..m5_max()
        });
        assert_eq!(odd.wired_limit_mb, Some(110_000));
        assert!(!odd.translated);
        assert_eq!(
            (odd.memory_bytes, odd.chip.as_deref(), odd.macos_major()),
            (None, None, None)
        );
        assert_eq!(MacFacts::default().macos_major(), None);
    }

    fn xsw_usage(total: u64, avail: u64, used: u64, encrypted: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        for value in [total, avail, used] {
            bytes.extend_from_slice(&value.to_ne_bytes());
        }
        bytes.extend_from_slice(&16_384u32.to_ne_bytes());
        bytes.extend_from_slice(&encrypted.to_ne_bytes());
        bytes
    }

    #[test]
    fn swap_usage_is_decoded_from_the_struct_bytes() {
        let bytes = xsw_usage(4 << 30, 3 << 30, 1 << 30, 1);
        assert_eq!(bytes.len(), SwapUsage::STRUCT_BYTES);
        assert_eq!(
            SwapUsage::decode(&bytes),
            Some(SwapUsage {
                total_bytes: 4 << 30,
                available_bytes: 3 << 30,
                used_bytes: 1 << 30,
                page_size: 16_384,
                encrypted: true,
            })
        );
        assert_eq!(
            SwapUsage::decode(&xsw_usage(0, 0, 0, 0)).map(|usage| usage.encrypted),
            Some(false)
        );
        // Short, long or inconsistent buffers are refused.
        assert_eq!(SwapUsage::decode(&bytes[..31]), None);
        assert_eq!(
            SwapUsage::decode(&[bytes.clone(), vec![0; 8]].concat()),
            None
        );
        assert_eq!(SwapUsage::decode(&xsw_usage(1, 0, 2, 0)), None);
        assert_eq!(SwapUsage::decode(&xsw_usage(1, 2, 0, 0)), None);
        assert_eq!(SwapUsage::decode(&[]), None);
    }

    #[test]
    fn lifetime_footprint_maxima_are_kept_raised_or_reported_missing() {
        assert_eq!(
            ProcessFootprint::from_counters(62_706_434_048, 101_200_000_000),
            ProcessFootprint {
                current_bytes: 62_706_434_048,
                lifetime_max_bytes: Some(101_200_000_000),
            }
        );
        assert_eq!(
            ProcessFootprint::from_counters(500, 0).lifetime_max_bytes,
            None
        );
        assert_eq!(
            ProcessFootprint::from_counters(500, 400).lifetime_max_bytes,
            Some(500)
        );
    }

    #[test]
    fn free_levels_are_whole_percentages() {
        assert_eq!(parse_free_percent("81\n"), Some(81));
        assert_eq!(parse_free_percent(" 0 "), Some(0));
        assert_eq!(parse_free_percent("100"), Some(100));
        for invalid in ["101", "-1", "12.5", "", "lots"] {
            assert_eq!(parse_free_percent(invalid), None, "{invalid:?}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn this_process_footprint_swap_and_free_memory_are_readable() {
        let usage = libproc::pid_rusage::RUsageInfoV4 {
            ri_phys_footprint: 7,
            ri_lifetime_max_phys_footprint: 9,
            ri_proc_start_abstime: 11,
            ..Default::default()
        };
        assert_eq!(
            FootprintCounters::from(&usage),
            FootprintCounters {
                phys_footprint: 7,
                lifetime_max_phys_footprint: 9,
                proc_start_abstime: 11,
            }
        );
        let mac = SystemMac;
        let footprint = mac.footprint(std::process::id()).unwrap();
        assert!(footprint.current_bytes > 0, "{footprint:?}");
        assert!(
            footprint
                .lifetime_max_bytes
                .is_none_or(|max| max >= footprint.current_bytes),
            "{footprint:?}"
        );
        assert_eq!(
            mac.footprint(u32::MAX).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let swap = mac.swap().expect("vm.swapusage");
        assert!(swap.page_size >= 4096, "{swap:?}");
        assert!(mac.free_percent().is_some());
        let sysctls = MacSysctls::read();
        assert!(sysctls.memory_bytes.is_some() && sysctls.os_version.is_some());
        assert!(!MacFacts::from_sysctls(&sysctls).translated);
    }
}

#[cfg(test)]
#[test]
fn backup_exclusion_rejects_links_and_nonprivate_directories() {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let link = root.join("link");
    symlink(&root, &link).unwrap();
    assert!(mark_cache(&link).is_err());
    let shared = root.join("shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        mark_cache(&shared).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn time_machine_mark_follows_the_cache_and_spares_its_sibling() {
    use std::{fs, os::unix::fs::DirBuilderExt};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let cache = root.join("cache");
    let moved = root.join("moved");
    let sibling = root.join("models");
    for path in [&cache, &sibling] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let marked =
        |path: &std::path::Path| rustix::fs::getxattr_query(path, EXCLUSION) == Ok(STICKY.len());
    assert!(!marked(&cache));
    exclude_cache_from_backup(&cache);
    fs::rename(&cache, &moved).unwrap();
    assert!(marked(&moved));
    assert!(!marked(&sibling));
    assert!(!marked(&root));
    // A temporary parent may itself be excluded, so also check the
    // directory attribute above.
    let output = super::command::run_within(
        std::path::Path::new("/usr/bin/tmutil"),
        &[std::ffi::OsStr::new("isexcluded"), moved.as_os_str()],
        std::time::Duration::from_secs(30),
    )
    .unwrap();
    assert!(output.contains("[Excluded]"));
}
