#!/usr/bin/env bash
# The tool end to end on Linux, for the e2e job in product.yml. It installs a real tool
# from tests/e2e-project, then checks that:
# - `check --sandbox require` fails without a sandbox even when every tool is up to date,
# - `install --offline` after `check` builds with no network and a read-only CARGO_HOME,
# - a tool that's skipped gets an `up-to-date` record, and one `check` prepared a `prepared` record,
# - `check --force` prepares an up-to-date tool for `install --offline --force`,
# - `install --sandbox require` builds in bwrap,
# - with cargo-auditable added (tests/e2e-auditable), both tools build in bwrap, `verify`
#   passes, `bin` holds only the tools' binaries, checksums and stamps, and ripgrep carries
#   its dependency list.
# It removes and installs bubblewrap with sudo and apt, and needs sfw, jq and objcopy.
#
# Usage: scripts/e2e.sh <work dir>, with cargo-project-tools on PATH.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
work=$1
rm -rf "$work"
cp -R "$repo/tests/e2e-project" "$work"
cd "$work"

fail() {
    echo "::error::$*" >&2
    exit 1
}
# Fail unless `file` has a record for `tool` (default ripgrep) that matches the jq `filter`.
expect() {
    local file=$1 filter=$2 tool=${3:-ripgrep}
    jq -e "select(.tool == \"$tool\" and $filter)" "$file" >/dev/null ||
        fail "no record with $filter in $file: $(cat "$file")"
}
# What the action does: no network, everything read-only but what `install` writes.
isolated() {
    local tools="$work/.project-tools"
    bwrap --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp --unshare-net \
        --bind "$tools/targets" "$tools/targets" \
        --bind "$tools/bin" "$tools/bin" \
        -- "$@"
}

echo "::group::Without a sandbox"
if command -v bwrap >/dev/null; then
    sudo apt-get remove -y bubblewrap
fi
cargo project-tools install --no-audit --sandbox off --message-format json \
    >install.jsonl 2>install.log || fail "install failed: $(cat install.log)"
expect install.jsonl '.kind == "built" and .sandbox == "none"'
if grep -q "to your PATH" install.log; then
    fail "cargo asked to add the bin directory to PATH"
fi
if cargo project-tools check --no-audit --sandbox require --message-format json \
    >require.jsonl 2>require.log; then
    fail "check --sandbox require passed without a sandbox"
fi
grep -q "a build sandbox is required" require.log ||
    fail "check failed for another reason: $(cat require.log)"
# The failure's record names the tool.
expect require.jsonl '.kind == "error"'
cargo project-tools check --no-audit --message-format json >check.jsonl
expect check.jsonl '.kind == "up-to-date"'
echo "::endgroup::"

echo "::group::Offline from what check prepared"
sudo apt-get install -y bubblewrap
# Ubuntu's AppArmor stops unprivileged user namespaces, which bwrap needs.
sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
if isolated curl -sS -m 5 https://index.crates.io/config.json; then
    fail "the isolated run has a network"
fi
if isolated touch "${CARGO_HOME:-$HOME/.cargo}/e2e-write"; then
    fail "the isolated run can write to CARGO_HOME"
fi
rm -rf .project-tools/bin/.stamps
cargo project-tools check --no-audit --message-format json >prepare.jsonl
expect prepare.jsonl '.kind == "prepared"'
[[ -f .project-tools/targets/ripgrep/prepared.json ]] || fail "check prepared nothing"
isolated cargo project-tools install --offline --no-audit --sandbox off \
    --message-format json >offline.jsonl
expect offline.jsonl '.kind == "built"'
[[ ! -f .project-tools/targets/ripgrep/prepared.json ]] || fail "prepared state used twice"
isolated cargo project-tools install --offline --no-audit --sandbox off \
    --message-format json >again.jsonl
expect again.jsonl '.kind == "up-to-date"'
# A forced offline rebuild of an up-to-date tool, from what `check --force` prepared.
cargo project-tools check --no-audit --force
isolated cargo project-tools install --offline --no-audit --sandbox off --force \
    --message-format json >forced.jsonl
expect forced.jsonl '.kind == "built"'
echo "::endgroup::"

echo "::group::In bwrap"
rm -rf .project-tools/bin/.stamps
cargo project-tools install --no-audit --sandbox require --message-format json >bwrap.jsonl
expect bwrap.jsonl '.kind == "built" and .sandbox == "bwrap"'
echo "::endgroup::"

echo "::group::With cargo-auditable, in bwrap"
# Its lock and approved review are committed; it builds first, in two stages, and then
# ripgrep is rebuilt with it.
mkdir -p .project-tools/crates/cargo-auditable
cp "$repo"/tests/e2e-auditable/* .project-tools/crates/cargo-auditable/
printf '\n[tool.cargo-auditable]\nversion = "0.7.8"\n' >>project-tools.toml
cargo project-tools install --no-audit --sandbox require --message-format json >auditable.jsonl
expect auditable.jsonl '.kind == "built" and .sandbox == "bwrap"' cargo-auditable
expect auditable.jsonl '.kind == "built" and .sandbox == "bwrap"'
cargo project-tools verify || fail "verify failed after the auditable install"
bin=$(find .project-tools/bin -mindepth 1 -maxdepth 1 -printf '%f\n' | sort | tr '\n' ' ')
[[ $bin == ".stamps cargo-auditable cargo-auditable.sha256 rg ripgrep.sha256 " ]] ||
    fail "unexpected files in .project-tools/bin: $bin"
objcopy --dump-section .dep-v0=rg.dep .project-tools/bin/rg ||
    fail "rg has no embedded dependency list"
python3 -I -c '
import json, sys, zlib
packages = json.loads(zlib.decompress(open(sys.argv[1], "rb").read()))["packages"]
sys.exit(not any(p.get("root") and p["name"] == "ripgrep" for p in packages))
' rg.dep || fail "rg's dependency list doesn't have ripgrep as its root"
echo "::endgroup::"
