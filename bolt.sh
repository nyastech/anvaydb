#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "${SCRIPT_DIR}"
# The commands read results and binaries from here, so ignore other settings.
export CARGO_TARGET_DIR="${SCRIPT_DIR}/target"
unset CARGO_BUILD_TARGET
# shellcheck source=scripts/bolt/functions.sh
source "${SCRIPT_DIR}/scripts/bolt/functions.sh"

case "${1:-help}" in
    setup) setup ;;
    format) format ;;
    check) check ;;
    fix) fix ;;
    build) build ;;
    test) run_tests ;;
    bench) bench "${@:2}" ;;
    clean_install) clean_install "${@:2}" ;;
    container) container "${@:2}" ;;
    lifecycle) lifecycle "${@:2}" ;;
    evals) evals ;;
    verify) verify "${@:2}" ;;
    all) all "${@:2}" ;;
    help) help ;;
    *)
        help >&2
        exit 2
        ;;
esac
