#!/usr/bin/env bash
# Regression test for `tests/verify-cli-convention-no-silent-skip.sh`:
# the CLI-convention verifier must check the recorder binary that Cargo
# actually built, wherever Cargo's target directory is, and must still
# fail loudly when there is no build.
#
# Cargo writes build output to the directory its configuration selects
# (`CARGO_TARGET_DIR`, `build.target-dir`, `--target-dir`), which some CI
# runners point outside the checkout. A verifier that looks for the binary
# under `<checkout>/target/debug/` then reports it missing, or verifies a
# stale binary an earlier build left there.
#
# The verifier is copied, unchanged, into a scratch checkout of a stub
# crate named `codetracer-fuel-recorder` whose `--help` / `--version`
# output satisfies every assertion of the verifier, so this test needs no
# full recorder build and leaves the real checkout untouched. Scenarios:
#
#   1. `CARGO_TARGET_DIR` points at an empty scratch directory and the
#      checkout has no `target/`: the verifier passes, the build lands in
#      the scratch directory, and no `target/` appears in the checkout.
#   2. As 1, but a stale binary under `<checkout>/target/debug/` advertises
#      `--format`: the verifier still passes, because it runs the fresh
#      build rather than the stale binary.
#   3. The stub crate does not compile: the verifier fails.
#
# Wire-up: see `Justfile` (`just lint` runs this script).
#
# Exit codes:
#   0  all scenarios behaved as expected
#   1  a scenario did not (the reason and the verifier's output are
#      printed to stderr)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
VERIFIER="${SCRIPT_DIR}/verify-cli-convention-no-silent-skip.sh"

WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT

fail() {
  echo "FAIL: $1" >&2
  if [[ -n "${2:-}" ]]; then
    echo "----- verifier output -----" >&2
    echo "$2" >&2
    echo "---------------------------" >&2
  fi
  exit 1
}

# make_checkout <dir>: a stub crate plus a copy of the verifier, laid out
# the way the verifier expects (it resolves the checkout as `tests/..`).
make_checkout() {
  local root="$1"
  mkdir -p "${root}/src" "${root}/tests"
  cp "${VERIFIER}" "${root}/tests/"
  cat > "${root}/Cargo.toml" <<'EOF'
[package]
name = "codetracer-fuel-recorder"
version = "0.1.0"
edition = "2021"

# Keep the stub out of any workspace above the scratch directory.
[workspace]
EOF
  cat > "${root}/src/main.rs" <<'EOF'
// Stub recorder: just enough CLI surface for the convention verifier.
// Env-var fallbacks it greps for: CODETRACER_FUEL_RECORDER_OUT_DIR,
// CODETRACER_FUEL_RECORDER_DISABLED.
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["--version"] => println!("codetracer-fuel-recorder 0.1.0"),
        ["record", "--help"] | ["replay", "--help"] => {
            println!("Options:\n  --out-dir <DIR>\n  -h, --help")
        }
        _ => {
            println!("Usage: codetracer-fuel-recorder <COMMAND>");
            println!("Convert a trace with `ct print`.");
            println!("Options:\n  -h, --help\n  -V, --version");
        }
    }
}
EOF
  ( cd "${root}" && cargo generate-lockfile --offline --quiet )
}

# run_verifier <checkout> <target-dir>: prints the verifier's output and
# returns its exit status.
run_verifier() {
  CARGO_TARGET_DIR="$2" bash "$1/tests/verify-cli-convention-no-silent-skip.sh" 2>&1
}

# ---------------------------------------------------------------------------
# 1. Empty scratch CARGO_TARGET_DIR, no target/ in the checkout
# ---------------------------------------------------------------------------

CHECKOUT="${WORK}/clean/codetracer-fuel-recorder"
TARGET_DIR="${WORK}/clean/cargo-target"
make_checkout "${CHECKOUT}"
mkdir -p "${TARGET_DIR}"

status=0
out="$(run_verifier "${CHECKOUT}" "${TARGET_DIR}")" || status=$?
if [[ "${status}" -ne 0 ]]; then
  fail "verifier exited ${status} with CARGO_TARGET_DIR=${TARGET_DIR}" "${out}"
fi
# Found by name anywhere under the target directory, so a
# CARGO_BUILD_TARGET triple directory or a Windows .exe does not fail
# this check falsely.
if [[ -z "$(find "${TARGET_DIR}" -type f \( -name codetracer-fuel-recorder \
    -o -name codetracer-fuel-recorder.exe \) -path '*/debug/*')" ]]; then
  fail "the recorder was not built into CARGO_TARGET_DIR=${TARGET_DIR}" "${out}"
fi
if [[ -e "${CHECKOUT}/target" ]]; then
  fail "the verifier created ${CHECKOUT}/target although CARGO_TARGET_DIR is set" "${out}"
fi
echo "ok: verifier passes with an out-of-tree CARGO_TARGET_DIR and creates no target/"

# ---------------------------------------------------------------------------
# 2. A stale binary under <checkout>/target/debug/ is not the one verified
# ---------------------------------------------------------------------------

CHECKOUT="${WORK}/stale/codetracer-fuel-recorder"
TARGET_DIR="${WORK}/stale/cargo-target"
make_checkout "${CHECKOUT}"
mkdir -p "${TARGET_DIR}" "${CHECKOUT}/target/debug"
cat > "${CHECKOUT}/target/debug/codetracer-fuel-recorder" <<'EOF'
#!/usr/bin/env bash
echo "stale recorder: --format <FORMAT> (CODETRACER_FORMAT); see ct print; --help --version --out-dir"
EOF
chmod +x "${CHECKOUT}/target/debug/codetracer-fuel-recorder"

status=0
out="$(run_verifier "${CHECKOUT}" "${TARGET_DIR}")" || status=$?
if [[ "${status}" -ne 0 ]]; then
  fail "verifier exited ${status}: it checked a stale binary instead of the build in CARGO_TARGET_DIR=${TARGET_DIR}" "${out}"
fi
echo "ok: verifier checks the fresh build, not a stale target/debug binary"

# ---------------------------------------------------------------------------
# 3. A failing build still fails the verifier
# ---------------------------------------------------------------------------

CHECKOUT="${WORK}/broken/codetracer-fuel-recorder"
TARGET_DIR="${WORK}/broken/cargo-target"
make_checkout "${CHECKOUT}"
mkdir -p "${TARGET_DIR}"
echo 'compile_error!("deliberately broken stub");' >> "${CHECKOUT}/src/main.rs"

status=0
out="$(run_verifier "${CHECKOUT}" "${TARGET_DIR}")" || status=$?
if [[ "${status}" -eq 0 ]]; then
  fail "verifier exited 0 although the recorder does not build" "${out}"
fi
echo "ok: verifier fails (exit ${status}) when the recorder does not build"

echo "verify-cli-convention-honours-cargo-target-dir: all checks passed"
