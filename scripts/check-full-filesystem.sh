#!/usr/bin/env bash
# Linux CI supplies two disposable tmpfs mounts. Never fill a shared volume.
set -euo pipefail

mountpoint -q /mnt/quip-tiny
mountpoint -q /mnt/quip-small

# Reject bind mounts, multiple views of the device and nested mounts.
mount=/mnt/quip-tiny
awk -v root="$mount" '
    { views[$3]++ }
    $5 == root { dev=$3; if ($4 != "/" || $(NF-2) != "tmpfs" || found++) exit 1 }
    index($5, root "/") == 1 { exit 1 }
    END { if (!found || views[dev] != 1) exit 1 }
' /proc/self/mountinfo
read -r blocks size free < <(stat -f -c '%b %S %a' "$mount")
[[ $blocks == "$free" && $((blocks * size)) == 65536 ]]
entry=$(find "$mount" -mindepth 1 -print -quit)
[[ -z $entry ]]

# A renamed or disabled test must fail the check even if Cargo exits zero.
run_test() {
    local name=$1
    shift
    cargo test --locked "$@" -- --format pretty --color never --exact "$name" |
        awk -v expected="test $name ... ok" '{print} $0 == expected {passed++} END {exit passed != 1}'
}

QUIP_TEST_TINY_FS=/mnt/quip-tiny run_test \
    fs::tests::a_full_file_system_reports_the_error_and_leaves_nothing_behind \
    -p quip-external-session --lib
QUIP_TEST_SMALL_VOLUME=/mnt/quip-small QUIP_TEST_REQUIRE_SMALL_VOLUME=1 run_test \
    storage::full_volume_refuses_mutations_and_fail_stops_unpersistable_fences \
    -p quip-cli --all-features --test failure_matrix
