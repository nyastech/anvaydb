# shellcheck shell=bash

CARGO_DENY_VERSION="0.22.3"
CARGO_NEXTEST_VERSION="0.9.152"

setup() {
    echo "[INFO] Installing build dependencies..."
    if [ "$(uname -s)" = "Linux" ]; then
        sudo apt-get update -y
        sudo apt-get install -y bubblewrap build-essential clang curl libclang-dev pkg-config shellcheck
    fi
    rustup toolchain install nightly --profile minimal --component rustfmt
    cargo nextest --version >/dev/null 2>&1 ||
        cargo install --locked cargo-nextest --version "${CARGO_NEXTEST_VERSION}"
    cargo deny --version >/dev/null 2>&1 ||
        cargo install --locked cargo-deny --version "${CARGO_DENY_VERSION}"
    echo "[OK] Setup completed!"
}

format() {
    cargo +nightly fmt --all
    echo "[OK] Format applied!"
}

fix() {
    cargo clippy --fix --workspace --all-targets --allow-dirty --allow-staged -- -D warnings
    format
}

check_rust_file_line_counts() {
    local max_lines=500 failed=0 file lines
    while IFS= read -r file; do
        [ -f "${file}" ] || continue
        lines="$(wc -l <"${file}")"
        if [ "${lines}" -gt "${max_lines}" ]; then
            echo "[ERROR] ${file} has ${lines} lines (limit ${max_lines})"
            failed=1
        fi
    done < <(git ls-files --cached --others --exclude-standard '*.rs')
    return "${failed}"
}

# Checks that need no build share no lock, so they run side by side. Every one
# is waited for, and any failure fails the command.
check_static() {
    local failed=0 pid
    local pids=()
    check_rust_file_line_counts &
    pids+=("$!")
    cargo +nightly fmt --all -- --check &
    pids+=("$!")
    shellcheck -x bolt bolt.sh scripts/bolt/*.sh &
    pids+=("$!")
    cargo deny --log-level error check &
    pids+=("$!")
    (cd scripts/verify && python3 -m unittest -q test_verify test_release) &
    pids+=("$!")
    for pid in "${pids[@]}"; do
        wait "${pid}" || failed=1
    done
    return "${failed}"
}

check() {
    echo "[INFO] Checking file sizes, formatting, scripts and dependencies..."
    check_static
    echo "[INFO] Running clippy lints..."
    cargo clippy --workspace --all-targets --locked -- -D warnings
    echo "[OK] Checks passed!"
}

build() {
    cargo build --workspace --release --locked
    echo "[OK] Build completed!"
}

# Which inputs a measurement comes from. Taken before it runs.
provenance() {
    python3 scripts/verify/verify.py provenance
}

# Drops old stamps and results first, so a failed run leaves neither behind.
unstamp() {
    local file
    for file in "$@"; do rm -f "${file}" "${file}.digest"; done
}

# Writes FILE.digest beside each result: the inputs it came from and its own
# checksum. A change of inputs meanwhile leaves a stamp that matches nothing.
# Failed runs are stamped too, so that a failure can be recorded as evidence.
stamp() {
    local digest="$1" file
    shift
    if [ "$(provenance)" != "${digest}" ]; then digest="changed-while-running"; fi
    for file in "$@"; do
        [ -f "${file}" ] || continue
        echo "${digest} $(sha256sum <"${file}" | cut -d" " -f1)" >"${file}.digest"
    done
}

run_tests() {
    local digest status=0 results=(target/nextest/default/tests.xml target/tmp/v02{a,b,c,c-rotation}-metrics.json target/tmp/v{07,08a,08b,10a,10b,12a,12c,12d,13b}-metrics.json)
    unstamp "${results[@]}"
    digest="$(provenance)"
    cargo nextest run --workspace --locked --no-fail-fast || status=$?
    if [ "${status}" -ne 0 ]; then
        stamp "${digest}" "${results[@]}"
        return "${status}"
    fi
    # The report does not cover these, so if they fail it is left unusable.
    cargo test --workspace --locked --doc
    stamp "${digest}" "${results[@]}"
    echo "[OK] Testing completed!"
}

# Builds a commit's server from a fresh copy of its files.
build_baseline() {
    rm -rf target/baseline/source target/baseline/build/release/anvaydb
    mkdir -p target/baseline/source
    # New timestamps (-m) make Cargo rebuild the server for every commit.
    git archive "$1" | tar -x -m -C target/baseline/source
    (cd target/baseline/source && cargo build --release --locked -p anvay-api --target-dir ../build)
}

# Runs one benchmark and stamps its report. A failed run reports what it
# measured. Without a report there is nothing to stamp.
measure() {
    local digest="$1" report="$2" status=0
    shift 2
    "$@" >"${report}" || status=$?
    if [ ! -s "${report}" ]; then rm -f "${report}"; fi
    stamp "${digest}" "${report}"
    if [ "${status}" -ne 0 ]; then return "${status}"; fi
    echo "[OK] Benchmark written to ${report}"
}

# A short development run by default. Pass --full for the acceptance workload,
# which counts only on an isolated runner. Name a benchmark to run only that one.
bench() {
    local which=(capture jobs index scale visibility recall vectors copies hybrid facts erase beliefs restore transfer) full=() name
    case "${1:-}" in capture | jobs | index | scale | visibility | recall | vectors | copies | hybrid | facts | erase | beliefs | restore | transfer) which=("$1") && shift ;; esac
    if [ "${1:-}" = --full ]; then full=(--full) && shift; fi
    if [ "$#" -gt 0 ]; then
        echo "[ERROR] usage: [BASELINE=<commit>] ./bolt bench [capture|jobs|index|scale|visibility|recall|vectors|copies|hybrid|facts|erase|beliefs|restore|transfer] [--full]" >&2
        return 2
    fi
    for name in "${which[@]}"; do "bench_${name}" ${full[@]+"${full[@]}"}; done
}

bench_jobs() {
    local digest report=target/v04-metrics.json
    unstamp "${report}"
    digest="$(provenance)"
    rm -f target/release/jobs-bench
    cargo build --release --locked -p jobs-bench
    measure "${digest}" "${report}" ./target/release/jobs-bench "$@"
}

bench_index() { bench_search index target/v05a-metrics.json "$@"; }
bench_scale() { bench_search scale target/v05b-metrics.json "$@"; }
bench_visibility() { bench_search visibility target/v03b-metrics.json "$@"; }
bench_recall() { bench_search recall target/v09a-metrics.json "$@"; }
bench_vectors() { bench_search vectors target/v06a-metrics.json "$@"; }
bench_copies() { bench_search copies target/v06b-metrics.json "$@"; }
bench_facts() { bench_search facts target/v07-facts-metrics.json "$@"; }
bench_erase() { bench_search erase target/v10a-erase-metrics.json "$@"; }
bench_restore() { bench_search restore target/v11-metrics.json "$@"; }
bench_transfer() { bench_search transfer target/v12a-transfer-metrics.json "$@"; }
bench_beliefs() { bench_search beliefs target/v08a-beliefs-metrics.json "$@"; }
bench_hybrid() { bench_search hybrid target/v09b-metrics.json "$@"; }

bench_search() {
    local digest name="$1" report="$2"
    shift 2
    unstamp "${report}"
    digest="$(provenance)"
    rm -f target/release/{anvaydb,recall-bench}
    cargo build --release --locked -p anvay-api -p recall-bench
    measure "${digest}" "${report}" ./target/release/recall-bench "${name}" "$@"
}

# V09a-13 and V09a-14. Needs Docker, directly or through sudo.
container() {
    local digest status=0 results=(target/container/tests.xml target/container/container.json)
    # What another image does says nothing about these files.
    if [[ " $* " == *" --image"* ]]; then
        echo "[ERROR] use scripts/verify/container.py to test an image that is there" >&2
        return 1
    fi
    unstamp "${results[@]}"
    digest="$(provenance)"
    python3 scripts/verify/container.py --output target/container "$@" || status=$?
    stamp "${digest}" "${results[@]}"
    return "${status}"
}

# V12b. Needs Docker with Compose, directly or through sudo.
lifecycle() {
    local digest status=0 results=(target/lifecycle/tests.xml target/lifecycle/v12b-metrics.json)
    if [[ " $* " == *" --image"* ]]; then
        echo "[ERROR] use scripts/verify/lifecycle.py to test an image that is there" >&2
        return 1
    fi
    unstamp "${results[@]}"
    digest="$(provenance)"
    python3 scripts/verify/lifecycle.py --output target/lifecycle "$@" || status=$?
    stamp "${digest}" "${results[@]}"
    return "${status}"
}

# BASELINE=<commit> also builds that commit and measures it in turn, so the
# report cannot name the wrong binary.
bench_capture() {
    local digest report=target/v03a-metrics.json
    unstamp "${report}"
    digest="$(provenance)"
    # Never measure an older build, whatever Cargo is configured to do.
    rm -f target/release/{anvaydb,capture-bench}
    cargo build --release --locked -p anvay-api -p capture-bench
    local options=(--server target/release/anvaydb "$@") commit
    if [ -n "${BASELINE:-}" ]; then
        commit="$(git rev-parse --verify "${BASELINE}^{commit}")"
        build_baseline "${commit}"
        options+=(--baseline-server target/baseline/build/release/anvaydb --baseline-commit "${commit}")
    fi
    measure "${digest}" "${report}" ./target/release/capture-bench "${options[@]}"
}

# V01a-01. Reuses compiled dependencies unless CLEAN=1, as acceptance requires.
clean_install() {
    local cache=(--dependency-cache target)
    if [ "${CLEAN:-0}" = 1 ]; then cache=(); fi
    local digest status=0 results=(target/clean-install/tests.xml target/clean-install/metrics.json)
    unstamp "${results[@]}"
    digest="$(provenance)"
    python3 scripts/verify/clean_install.py --output target/clean-install "${cache[@]}" "$@" ||
        status=$?
    stamp "${digest}" "${results[@]}"
    return "${status}"
}

# V13a: tests the LongMemEval harness with made-up histories. It measures no speed, so the
# server of the tests will do.
evals() {
    local digest status=0 results=(target/evals/tests.xml target/evals/v13a-metrics.json)
    unstamp "${results[@]}"
    digest="$(provenance)"
    cargo build --locked -p anvay-api
    python3 -B evals/longmemeval/check.py --server target/debug/anvaydb --output target/evals || status=$?
    stamp "${digest}" "${results[@]}"
    return "${status}"
}

# Blocks until every step due in this phase has PASS evidence for these inputs.
verify() {
    python3 scripts/verify/verify.py evidence --base origin/main "$@"
}

all() {
    check
    run_tests
    evals
    bench "$@"
}

help() {
    echo "Usage: ./bolt <setup|format|check|fix|build|test|bench|clean_install|container|lifecycle|evals|verify|all>"
}
