#!/bin/sh
# Re-derive and assert the deterministic control-repository invariants.
#
#   sh fixtures/repos/scripts/verify.sh [--out DIR]
#
# This validates fixture structure without needing the Rust scanner:
# commit metadata, key placement/line numbers, history removal, binary sizes,
# and the double-check that clean-repo contains no key-shaped value.
set -u

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
OUT="$ROOT/.generated"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --out)
            [ "$#" -ge 2 ] || { echo 'error: --out needs a value' >&2; exit 2; }
            OUT=$2
            shift 2
            ;;
        -h|--help)
            echo 'usage: verify.sh [--out DIR]'
            exit 0
            ;;
        *)
            echo "error: unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

failures=0
check() {
    label=$1
    shift
    if "$@"; then
        printf 'ok   %s\n' "$label"
    else
        printf 'FAIL %s\n' "$label"
        failures=$((failures + 1))
    fi
}

fail_msg() {
    printf 'FAIL %s\n' "$1"
    failures=$((failures + 1))
}

sha256_hex() {
    if command -v sha256sum >/dev/null 2>&1; then
        printf '%s' "$1" | sha256sum | cut -c1-24
    elif command -v shasum >/dev/null 2>&1; then
        printf '%s' "$1" | shasum -a 256 | cut -c1-24
    else
        printf '%s' "$1" | openssl dgst -sha256 -r | cut -c1-24
    fi
}
derive() {
    printf '%s%s' "$1" "$(sha256_hex "$2")"
}

# Build the OpenAI prefix from fragments so this recipe never contains a
# credential-shaped literal at rest. Must match generate.sh.
openai_prefix='s'
openai_prefix="${openai_prefix}k-proj-"
anthropic_prefix='sk-'"ant-"'api03-'
head_key=$(derive "$openai_prefix" 'akc-fixture-v1|head-key-repo|settings')
history_key=$(derive "$anthropic_prefix" 'akc-fixture-v1|history-key-repo|legacy-env')
fake_test_key=$(derive "$anthropic_prefix" 'akc-fixture-v1|fake-key-repo|test-fixture')
openai_placeholder='sk-'"your-openai-api-key-here"
deepseek_placeholder='sk-'"dummy-dummy-dummy-dummy"
anthropic_placeholder=${anthropic_prefix}'placeholder-placeholder-placeholder'

if [ ! -d "$OUT" ]; then
    echo "error: $OUT does not exist; run generate.sh first" >&2
    exit 2
fi

for name in clean-repo head-key-repo history-key-repo fake-key-repo binary-large-repo; do
    dir="$OUT/$name"
    if [ ! -d "$dir/.git" ]; then
        fail_msg "$name: missing generated .git (run generate.sh)"
        continue
    fi
    check "$name: branch is main" test "$(git -C "$dir" rev-parse --abbrev-ref HEAD)" = 'main'
    check "$name: author is fixed" test "$(git -C "$dir" log -1 --format='%an|%ae')" = 'AKC Fixtures|fixtures@akc.invalid'
    check "$name: no python files" test -z "$(git -C "$dir" ls-files '*.py')"
done

# clean-repo ---------------------------------------------------------------
if [ -d "$OUT/clean-repo/.git" ]; then
    if git -C "$OUT/clean-repo" grep -qE 'sk-[A-Za-z0-9_-]{20,}|AIza[0-9A-Za-z_-]{35}' HEAD; then
        fail_msg 'clean-repo: key-shaped value found at HEAD'
    else
        printf 'ok   %s\n' 'clean-repo: no key-shaped value at HEAD'
    fi
    check 'clean-repo: 1 commit' test "$(git -C "$OUT/clean-repo" rev-list --count HEAD)" = '1'
fi

# head-key-repo ------------------------------------------------------------
if [ -d "$OUT/head-key-repo/.git" ]; then
    grep_line=$(git -C "$OUT/head-key-repo" grep -nF "$head_key" HEAD || true)
    check 'head-key-repo: key at config/settings.env:3' \
        test "$grep_line" = "HEAD:config/settings.env:3:OPENAI_API_KEY=$head_key"
    check 'head-key-repo: 2 commits' test "$(git -C "$OUT/head-key-repo" rev-list --count HEAD)" = '2'
    check 'head-key-repo: HEAD date fixed' \
        test "$(git -C "$OUT/head-key-repo" log -1 --format=%aI)" = '2026-01-05T12:20:00Z'
fi

# history-key-repo ---------------------------------------------------------
if [ -d "$OUT/history-key-repo/.git" ]; then
    if git -C "$OUT/history-key-repo" grep -qF "$history_key" HEAD; then
        fail_msg 'history-key-repo: historical key leaked into HEAD'
    else
        printf 'ok   %s\n' 'history-key-repo: key absent from HEAD'
    fi
    check 'history-key-repo: deploy/legacy.env absent at HEAD' \
        test ! -e "$OUT/history-key-repo/deploy/legacy.env"
    hit=$(git -C "$OUT/history-key-repo" log --all --reverse --format=%H -S "$history_key" | head -n 1)
    if [ -n "$hit" ]; then
        printf 'ok   %s\n' "history-key-repo: key introduced by $hit"
        line=$(git -C "$OUT/history-key-repo" show "$hit:deploy/legacy.env" | sed -n '3p')
        check 'history-key-repo: historical key at deploy/legacy.env:3' \
            test "$line" = "ANTHROPIC_API_KEY=$history_key"
    else
        fail_msg 'history-key-repo: key not found in history'
    fi
    check 'history-key-repo: 3 commits' test "$(git -C "$OUT/history-key-repo" rev-list --count HEAD)" = '3'
fi

# fake-key-repo ------------------------------------------------------------
if [ -d "$OUT/fake-key-repo/.git" ]; then
    check 'fake-key-repo: deepseek placeholder at config/example.env:3' \
        test "$(sed -n '3p' "$OUT/fake-key-repo/config/example.env")" = "DEEPSEEK_API_KEY=$deepseek_placeholder"
    check 'fake-key-repo: openai placeholder at docs/provisioning.md:5' \
        test "$(sed -n '5p' "$OUT/fake-key-repo/docs/provisioning.md")" = "OPENAI_API_KEY=$openai_placeholder"
    check 'fake-key-repo: anthropic placeholder at fixtures/placeholder.txt:1' \
        test "$(sed -n '1p' "$OUT/fake-key-repo/fixtures/placeholder.txt")" = "ANTHROPIC_API_KEY=$anthropic_placeholder"
    check 'fake-key-repo: test key at tests/fixtures/sample.ts:2' \
        test "$(sed -n '2p' "$OUT/fake-key-repo/tests/fixtures/sample.ts")" = "export const apiKey = \"$fake_test_key\";"
fi

# binary-large-repo --------------------------------------------------------
if [ -d "$OUT/binary-large-repo/.git" ]; then
    check 'binary-large-repo: oversize.txt is 2097153 bytes' \
        test "$(wc -c <"$OUT/binary-large-repo/big/oversize.txt" | tr -d ' ')" = '2097153'
    check 'binary-large-repo: archive.bin is 4096 bytes' \
        test "$(wc -c <"$OUT/binary-large-repo/assets/archive.bin" | tr -d ' ')" = '4096'
    if od -An -tx1 -N16 "$OUT/binary-large-repo/assets/archive.bin" | grep -q '00 00'; then
        printf 'ok   %s\n' 'binary-large-repo: archive.bin starts with NUL bytes'
    else
        fail_msg 'binary-large-repo: archive.bin does not look binary'
    fi
    if grep -q 'const key = "sk-' "$OUT/binary-large-repo/node_modules/example-package/index.js"; then
        printf 'ok   %s\n' 'binary-large-repo: node_modules contains a synthetic key'
    else
        fail_msg 'binary-large-repo: node_modules key missing'
    fi
    if grep -q 'VENDOR_API_KEY=sk-' "$OUT/binary-large-repo/vendor/lib/config.env"; then
        printf 'ok   %s\n' 'binary-large-repo: vendor contains a synthetic key'
    else
        fail_msg 'binary-large-repo: vendor key missing'
    fi
fi

if grep -RIn --include='*.py' '' "$OUT" >/dev/null 2>&1; then
    fail_msg 'generated output unexpectedly contains Python files'
fi

echo
if [ "$failures" -ne 0 ]; then
    echo "verify: $failures failure(s)" >&2
    exit 1
fi
echo 'verify: all checks passed'
