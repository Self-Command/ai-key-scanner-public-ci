#!/bin/sh
# Kingfisher stub for ai-key-scanner tests. NOT a real scanner.
#
# Mode selection (first match wins):
#   1. AKC_KINGFISHER_STUB_MODE environment variable
#   2. an argument of the form --akc-stub-mode=<mode> or --mode=<mode>
#   3. a bare mode argument (normal, timeout, exit-nonzero, invalid-json,
#      duplicate-coverage)
#   4. default: normal
#
# The adapter may pass "scan", repository paths and real Kingfisher flags; the
# stub ignores all of them except the mode selectors above.
set -u

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
MODE=${AKC_KINGFISHER_STUB_MODE:-}

if [ -z "$MODE" ]; then
    for arg in "$@"; do
        case "$arg" in
            --akc-stub-mode=*) MODE=${arg#*=} ;;
            --mode=*) MODE=${arg#*=} ;;
            normal|timeout|exit-nonzero|invalid-json|duplicate-coverage) MODE=$arg ;;
        esac
    done
fi
[ -n "$MODE" ] || MODE=normal

SLEEP=${AKC_KINGFISHER_STUB_SLEEP:-600}
EXITCODE=${AKC_KINGFISHER_STUB_EXIT:-3}

case "$MODE" in
    normal)
        cat "$HERE/samples/normal.json"
        exit 0
        ;;
    timeout)
        cat "$HERE/samples/timeout.json"
        sleep "$SLEEP"
        exit 0
        ;;
    exit-nonzero)
        cat "$HERE/samples/exit-nonzero.json"
        printf '%s\n' 'AKC kingfisher stub: simulated scanner failure (fixture mode: exit-nonzero)' >&2
        exit "$EXITCODE"
        ;;
    invalid-json)
        cat "$HERE/samples/invalid-json.json"
        exit 0
        ;;
    duplicate-coverage)
        cat "$HERE/samples/duplicate-coverage.json"
        exit 0
        ;;
    *)
        printf 'AKC kingfisher stub: unknown mode: %s\n' "$MODE" >&2
        exit 64
        ;;
esac
