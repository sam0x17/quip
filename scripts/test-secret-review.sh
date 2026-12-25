#!/usr/bin/env bash
# Build the terminal and daemon separately to keep the client-only boundary.
# Both use isolated temporary paths, a loopback provider and synthetic TLS.
set -euo pipefail
cd "$(dirname "$0")/.."
umask 077

test_binary() {
    local crate=$1
    shift
    cargo test --offline --locked -j1 -p "$crate" --lib --no-run --message-format=json "$@" |
        python3 -IBS -c '
import json, sys
name = sys.argv[1].replace("-", "_")
paths = []
for line in sys.stdin:
    event = json.loads(line)
    if event["reason"] == "compiler-message":
        print(event["message"]["rendered"], file=sys.stderr)
    if (event["reason"] == "compiler-artifact" and event["target"]["name"] == name
            and event["profile"]["test"] and event["executable"]):
        paths.append(event["executable"])
if len(paths) != 1:
    sys.exit("expected one test binary for " + name)
print(paths[0])
' "$crate"
}

# The live executor gates creation of the synthetic child checkout through
# its normal helper. The runtime unit-test binary cannot serve that role.
helper=$(cargo build --offline --locked -j1 -p quip-tools --features native --bin quip-tools-exec-helper --message-format=json |
    python3 -IBS -c '
import json, sys
paths = []
for line in sys.stdin:
    event = json.loads(line)
    if event["reason"] == "compiler-message":
        print(event["message"]["rendered"], file=sys.stderr)
    if (event["reason"] == "compiler-artifact" and event["target"]["name"] == "quip-tools-exec-helper"
            and event["executable"]):
        paths.append(event["executable"])
if len(paths) != 1:
    sys.exit("expected one execution helper")
print(paths[0])
')
terminal=$(test_binary quip-tui)
daemon=$(test_binary quip-runtime --features native-secrets,review-fixtures --config profile.test.package.sha2.opt-level=3)
child=terminal::input::edit::slots::access::tests::journey::review_client
parent=server::secret_review::journey::terminal_journey
# The harness returns success for an empty filter. Require both entry points.
"$terminal" --ignored --list --exact "$child" | grep -Fx "$child: test"
"$daemon" --ignored --list --exact "$parent" | grep -Fx "$parent: test"
QUIP_TEST_REVIEW_GIT_HELPER="$helper" QUIP_TEST_REVIEW_CLIENT="$terminal" "$daemon" --ignored --exact "$parent" --nocapture

# Exercise the installed peer checks in a private copy. Leave Cargo's
# original executable intact, including its debugging information.
case "$(uname -s)" in
    Linux|Darwin)
        fixture=$(mktemp -d "$(dirname "$daemon")/review.XXXXXXXX")
        trap 'rm -f "$fixture/quip"; rmdir "$fixture"' EXIT
        strip -o "$fixture/quip" "$daemon"
        chmod 700 "$fixture/quip"
        for name in server::secret_review::journey::mounted::installed_private_turn \
                    service::review::client::tests::installed::installed_peers_reject_replacement_of_the_staged_image; do
            "$fixture/quip" --ignored --list --exact "$name" | grep -Fx "$name: test"
            QUIP_TEST_REVIEW_GIT_HELPER="$helper" "$fixture/quip" --ignored --exact "$name"
        done
        ;;
esac
