#!/usr/bin/env bash
# Formal verification and undefined-behaviour checks.
#
#   tools/verify.sh [--kani-only|--miri-only] [-- EXTRA KANI ARGS...]
#
# Kani proofs live in `#[cfg(kani)] mod proofs` blocks and are compiled only
# here. Extra Kani arguments (for example `--harness NAME`) go after `--`.
# Miri runs the listed test filters under tools/isolated-test.sh.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"

kani_version=0.68.0
miri_toolchain="${MIRI_TOOLCHAIN:-nightly-2026-11-24}"
harness_timeout="${KANI_HARNESS_TIMEOUT:-600s}"
# Harnesses run in parallel; each CBMC process can need several GB, so the
# default keeps peak memory within a host of about 32 GB.
kani_jobs="${KANI_JOBS:-4}"
miri_base="-Zmiri-disable-isolation"
# One `cargo test` name filter per run, with the extra Miri flags it needs.
# `ffi::tests::boundary_` starts Core, whose process-wide runtime thread is
# still running at exit; Miri reports that as a leak, so only that test runs
# with -Zmiri-ignore-leaks. Ownership pairs that start no thread keep the
# leak check (`ffi::tests::owned_`).
miri_runs=(
    "ffi::tests::owned_|"
    "ffi::tests::boundary_|-Zmiri-ignore-leaks"
    "diagnostics::|"
    "audio::pulse::callback_tests::|"
    "runtime::pulse::callback_tests::|"
    "runtime::pulse::recording::callback_tests::|"
    # A failed artwork request is answered on the process-wide runtime thread,
    # which the test therefore starts and which outlives it (as for boundary_).
    "ffi::tests::artwork_requests_|-Zmiri-ignore-leaks"
    "jellyfin::device_name_tests::|"
)

usage() { echo "usage: tools/verify.sh [--kani-only|--miri-only] [-- KANI ARGS...]" >&2; exit 2; }

run_kani=1
run_miri=1
extra=()
while [ $# -gt 0 ]; do
    case "$1" in
        --kani-only) run_miri=0 ;;
        --miri-only) run_kani=0 ;;
        --) shift; extra=("$@"); break ;;
        *) echo "verify.sh: unknown option: $1" >&2; usage ;;
    esac
    shift
done
[ "$run_kani" = 1 ] || [ "$run_miri" = 1 ] || { echo "verify.sh: nothing to run" >&2; usage; }
if [ "$run_kani" = 0 ] && [ "${#extra[@]}" -gt 0 ]; then
    echo "verify.sh: Kani arguments given with --miri-only" >&2
    usage
fi

# cargo kani has no --locked: fail early if Cargo.lock would change.
cargo metadata --manifest-path "$root/Cargo.toml" --locked --format-version 1 >/dev/null

status=0
log="$(mktemp)"
trap 'rm -f "$log"' EXIT
if [ "$run_kani" = 1 ]; then
    version="$(cargo kani --version 2>/dev/null || true)"
    case "$version" in
        *"Kani Rust Verifier $kani_version"*) ;;
        *) echo "verify.sh: Kani $kani_version is required, found: ${version:-none}" >&2; exit 1 ;;
    esac
    # Kani's stderr is merged into the log so the cover check sees all output.
    CARGO_TARGET_DIR="$root/target/kani" cargo kani \
        --manifest-path "$root/Cargo.toml" --lib \
        -Z unstable-options -Z stubbing \
        --harness-timeout "$harness_timeout" -j "$kani_jobs" --output-format=terse \
        "${extra[@]}" 2>&1 | tee "$log" || status=1
    # Every `kani::cover!` must be satisfied (see tools/kani-covers.awk).
    # A harness filter normally waives the "at least one cover summary" check;
    # KANI_REQUIRE_COVERS=1 keeps it (CI shards are filtered but all have covers).
    unfiltered="${#extra[@]}"
    [ "${KANI_REQUIRE_COVERS:-0}" = 1 ] && unfiltered=0
    if ! awk -v unfiltered="$unfiltered" -f "$root/tools/kani-covers.awk" "$log"; then
        status=1
    fi
fi

if [ "$run_miri" = 1 ]; then
    for run in "${miri_runs[@]}"; do
        filter="${run%%|*}"
        flags="${run#*|}"
        echo "== miri: $filter"
        CARGO_TARGET_DIR="$root/target/miri" MIRIFLAGS="$miri_base${flags:+ $flags}" \
            bash "$root/tools/isolated-test.sh" \
            cargo "+$miri_toolchain" miri test --manifest-path "$root/Cargo.toml" \
            --lib --locked -- "$filter" 2>&1 | tee "$log" || status=1
        # `cargo test` succeeds when a filter matches nothing: a renamed test
        # would silently lose its Miri coverage.
        if ! grep -Eq 'test result: ok\. [1-9][0-9]* passed' "$log"; then
            echo "verify.sh: Miri filter $filter ran no test" >&2
            status=1
        fi
    done
fi
exit "$status"
