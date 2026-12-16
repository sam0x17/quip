//! Read-only samples. An engine may share a worker across sessions and
//! split it across cards. Count only memory the driver reports for that
//! worker, never memory from other users of the same cards.
use quip_runtime::capacity::host::{
    choice::gpu_status_id,
    gpu::{NVIDIA_SMI, parse_compute_apps, valid_uuid},
};
use quip_tui::dashboard::Card;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

async fn query(fields: &str) -> Option<String> {
    let mut query = Command::new(NVIDIA_SMI);
    query
        .env_clear()
        .args([fields, "--format=csv,noheader,nounits"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let result = timeout(Duration::from_secs(2), query.output())
        .await
        .ok()?
        .ok()?;
    if !result.status.success() {
        return None;
    }
    String::from_utf8(result.stdout).ok()
}

fn identity(root: &Path, pid: u32) -> Option<(u32, u64)> {
    let stat = std::fs::read_to_string(root.join(pid.to_string()).join("stat")).ok()?;
    let mut fields = stat.get(stat.rfind(')')? + 1..)?.split_whitespace();
    let parent = fields.nth(1)?.parse().ok()?;
    let born = fields.nth(17)?.parse().ok()?;
    Some((parent, born))
}

pub(super) async fn sample(router: Option<u32>) -> Vec<Card> {
    if !cfg!(target_os = "linux") {
        return vec![];
    }
    let root = Path::new("/proc");
    let router = router.and_then(|pid| Some((pid, identity(root, pid)?)));
    let (devices, processes) = tokio::join!(
        query("--query-gpu=uuid,index,name,memory.total,memory.free,utilization.gpu"),
        async {
            router?;
            query("--query-compute-apps=gpu_uuid,pid,used_memory").await
        }
    );
    let router = router.filter(|(pid, before)| identity(root, *pid) == Some(*before));
    cards(
        devices.as_deref().unwrap_or_default(),
        processes.as_deref(),
        |pid| {
            router.is_some_and(|(owner, (_, start))| {
                identity(root, pid).is_some_and(|(parent, born)| parent == owner && born >= start)
            })
        },
    )
}

fn cards(devices: &str, processes: Option<&str>, owned: impl Fn(u32) -> bool) -> Vec<Card> {
    let apps = processes.and_then(parse_compute_apps).unwrap_or_default();
    let mut cards: Vec<_> = devices
        .lines()
        .filter_map(|row| {
            let mut fields = row.split(',').map(str::trim);
            let id = fields.next()?;
            if !valid_uuid(id) {
                return None;
            }
            let index = fields.next()?.parse().ok();
            let name = fields.next()?.to_owned();
            let total_mib = fields.next()?.parse().ok().filter(|n| *n > 0);
            let free_mib = fields
                .next()?
                .parse()
                .ok()
                .filter(|n| total_mib.is_some_and(|size| *n <= size));
            let utilization = fields.next()?.parse().ok().filter(|n| *n <= 100);
            if fields.next().is_some() {
                return None;
            }
            let mut matching = apps
                .iter()
                .filter(|p| p.gpu_uuid.eq_ignore_ascii_case(id) && owned(p.pid));
            let first = matching.next();
            // A router switch can span the samples. Do not attribute an
            // ambiguous reading or a larger number than this card has in use.
            let single = first.filter(|_| matching.next().is_none());
            let worker_mib = single.and_then(|p| p.used_mib).filter(|mib| {
                total_mib
                    .zip(free_mib)
                    .is_none_or(|(total, free)| *mib <= total - free)
            });
            Some(Card {
                device_id: gpu_status_id(id),
                index,
                name,
                total_mib,
                free_mib,
                utilization,
                worker_mib,
                worker: single.is_some(),
            })
        })
        .collect();
    cards.sort_by_key(|card| card.index);
    cards
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: &str = "GPU-01234567-abcd-4321-abcd-0123456789ab";
    const B: &str = "GPU-81234567-abcd-4321-abcd-0123456789ab";

    #[test]
    fn split_worker_is_attributed_by_uuid_and_parent_not_card_order() {
        let devices = format!("{B}, 1, RTX, 24576, 2048, 98\n{A}, 0, RTX, 24576, 8000, 72");
        let processes = format!("{A}, 13, 5000\n{B}, 12, 20000\n{A}, 12, 11000");
        let rows = cards(&devices, Some(&processes), |pid| pid == 12);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].device_id, gpu_status_id(A));
        assert_eq!(rows[1].device_id, gpu_status_id(B));
        assert_eq!(rows[0].worker_mib, Some(11000));
        assert_eq!(rows[1].worker_mib, Some(20000));
        assert_eq!(rows[1].utilization, Some(98));
        assert!(
            cards(&devices, Some(&processes), |_| false)
                .iter()
                .all(|c| !c.worker)
        );
    }

    #[test]
    fn no_invented_zeroes_or_inconsistent_memory_splits() {
        let devices = format!("{A}, 0, RTX, 100, 30, [N/A]\n{B}, 1, RTX, 0, 5, 101");
        let processes = format!("{A}, 12, 80\n{B}, 12, [N/A]");
        let rows = cards(&devices, Some(&processes), |_| true);
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .all(|c| c.worker && c.worker_mib.is_none() && c.utilization.is_none())
        );
        assert_eq!(rows[1].total_mib, None);
        assert!(cards(&devices, None, |_| true).iter().all(|c| !c.worker));
    }
}
