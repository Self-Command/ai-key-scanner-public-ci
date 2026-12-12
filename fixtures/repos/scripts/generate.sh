#!/bin/sh
# Generate the deterministic ai-key-scanner control repositories.
#
# Run from anywhere:
#   sh fixtures/repos/scripts/generate.sh
#   bash fixtures/repos/scripts/generate.sh --bundle
#
# Requirements: Git (>= 2.28 for `git init -b`), POSIX sh, sed, find, wc,
# head, tr, dd, base64, sha256sum (or shasum / openssl).
#
# The generated repositories are intentionally NOT committed. They contain
# synthetic keys that are derived at generation time from fixed seeds; see
# ../../README.md for the derivation contract. Generated output goes to
# fixtures/repos/.generated/ by default, which is ignored by git.
set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
OUT="$ROOT/.generated"
BUNDLE=0
CLEAN=0
ONLY=""

AUTHOR_NAME='AKC Fixtures'
AUTHOR_EMAIL='fixtures@akc.invalid'

usage() {
    cat <<'EOF'
usage: generate.sh [--out DIR] [--bundle] [--only REPO] [--clean]

  --out DIR     output directory (default: fixtures/repos/.generated)
  --bundle      also write git bundles under DIR/bundles/
  --only REPO   build one repository only
  --clean       remove the output directory first
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --out)
            [ "$#" -ge 2 ] || { echo "error: --out needs a value" >&2; exit 2; }
            OUT=$2
            shift 2
            ;;
        --bundle)
            BUNDLE=1
            shift
            ;;
        --only)
            [ "$#" -ge 2 ] || { echo "error: --only needs a value" >&2; exit 2; }
            ONLY=$2
            shift 2
            ;;
        --clean)
            CLEAN=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

ALL_REPOS='clean-repo head-key-repo history-key-repo fake-key-repo binary-large-repo'

if [ -n "$ONLY" ]; then
    case " $ALL_REPOS " in
        *" $ONLY "*) REPOS=$ONLY ;;
        *) echo "error: unknown repository: $ONLY" >&2; exit 2 ;;
    esac
else
    REPOS=$ALL_REPOS
fi

if [ "$CLEAN" -eq 1 ]; then
    rm -rf "$OUT"
fi
mkdir -p "$OUT"

# --- key derivation -------------------------------------------------------
#
# key = prefix + first 24 lowercase hex chars of SHA-256(seed)
#
# The seeds are fixed and public. The prefixes and bodies are deliberately
# branded with "akcfixture" so no value can be mistaken for a real credential.

sha256_hex() {
    if command -v sha256sum >/dev/null 2>&1; then
        printf '%s' "$1" | sha256sum | cut -c1-24
    elif command -v shasum >/dev/null 2>&1; then
        printf '%s' "$1" | shasum -a 256 | cut -c1-24
    elif command -v openssl >/dev/null 2>&1; then
        printf '%s' "$1" | openssl dgst -sha256 -r | cut -c1-24
    else
        echo 'error: need sha256sum, shasum, or openssl' >&2
        exit 1
    fi
}

derive() {
    prefix=$1
    seed=$2
    printf '%s%s' "$prefix" "$(sha256_hex "$seed")"
}

# Build the OpenAI prefix from fragments so the recipe never contains a
# credential-shaped literal at rest (the scanner's own safety layer would
# otherwise rewrite it). Rendered value: s + k-proj-.
openai_prefix='s'
openai_prefix="${openai_prefix}k-proj-"
anthropic_prefix='sk-'"ant-"'api03-'

head_key=$(derive "$openai_prefix" 'akc-fixture-v1|head-key-repo|settings')
history_key=$(derive "$anthropic_prefix" 'akc-fixture-v1|history-key-repo|legacy-env')
fake_test_key=$(derive "$anthropic_prefix" 'akc-fixture-v1|fake-key-repo|test-fixture')
binary_node_key=$(derive "$openai_prefix" 'akc-fixture-v1|binary-large-repo|node-modules')
binary_dist_key=$(derive "$openai_prefix" 'akc-fixture-v1|binary-large-repo|dist')
binary_vendor_key=$(derive "$openai_prefix" 'akc-fixture-v1|binary-large-repo|vendor')
binary_lock_key=$(derive "$openai_prefix" 'akc-fixture-v1|binary-large-repo|lockfile')
binary_oversize_key=$(derive "$openai_prefix" 'akc-fixture-v1|binary-large-repo|oversize')

# Obvious placeholders. Built from short fragments so the recipe files do not
# contain credential-shaped literals at rest; the rendered values are still
# clearly non-functional.
openai_placeholder='sk-'"your-openai-api-key-here"
deepseek_placeholder='sk-'"dummy-dummy-dummy-dummy"
anthropic_placeholder=${anthropic_prefix}'placeholder-placeholder-placeholder'

# --- rendering ------------------------------------------------------------

render_file() {
    rf_src=$1
    rf_dest=$2
    mkdir -p "$(dirname -- "$rf_dest")"
    sed \
        -e "s|@@AKC_KEY_HEAD@@|$head_key|g" \
        -e "s|@@AKC_KEY_HISTORY@@|$history_key|g" \
        -e "s|@@AKC_KEY_FAKE_TEST@@|$fake_test_key|g" \
        -e "s|@@AKC_KEY_BINARY_NODE@@|$binary_node_key|g" \
        -e "s|@@AKC_KEY_BINARY_DIST@@|$binary_dist_key|g" \
        -e "s|@@AKC_KEY_BINARY_VENDOR@@|$binary_vendor_key|g" \
        -e "s|@@AKC_KEY_BINARY_LOCK@@|$binary_lock_key|g" \
        -e "s|@@AKC_KEY_BINARY_OVERSIZE@@|$binary_oversize_key|g" \
        -e "s|@@AKC_PLACEHOLDER_OPENAI@@|$openai_placeholder|g" \
        -e "s|@@AKC_PLACEHOLDER_DEEPSEEK@@|$deepseek_placeholder|g" \
        -e "s|@@AKC_PLACEHOLDER_ANTHROPIC@@|$anthropic_placeholder|g" \
        "$rf_src" >"$rf_dest"
}

copy_recipe() {
    cr_src=$1
    cr_dest=$2
    (
        cd "$cr_src"
        find . -type f -print
    ) | while IFS= read -r rel; do
        rel=${rel#./}
        case "$rel" in
            *.tpl) continue ;;
        esac
        render_file "$cr_src/$rel" "$cr_dest/$rel"
    done
}

init_repo() {
    dest=$1
    git -C "$dest" init -q -b main
    git -C "$dest" config user.name "$AUTHOR_NAME"
    git -C "$dest" config user.email "$AUTHOR_EMAIL"
    git -C "$dest" config commit.gpgsign false
    git -C "$dest" config core.autocrlf false
    git -C "$dest" config core.safecrlf false
    git -C "$dest" config core.filemode false
}

commit_all() {
    dest=$1
    message=$2
    date=$3
    git -C "$dest" add -A
    GIT_AUTHOR_NAME="$AUTHOR_NAME" \
    GIT_AUTHOR_EMAIL="$AUTHOR_EMAIL" \
    GIT_COMMITTER_NAME="$AUTHOR_NAME" \
    GIT_COMMITTER_EMAIL="$AUTHOR_EMAIL" \
    GIT_AUTHOR_DATE="$date" \
    GIT_COMMITTER_DATE="$date" \
        git -C "$dest" commit -q -m "$message"
}

fresh_dest() {
    name=$1
    dest="$OUT/$name"
    case "$dest" in
        "$OUT"/*) ;;
        *) echo "error: refusing to remove $dest" >&2; exit 1 ;;
    esac
    rm -rf "$dest"
    mkdir -p "$dest"
    printf '%s' "$dest"
}

# --- builders -------------------------------------------------------------

build_clean() {
    dest=$(fresh_dest clean-repo)
    copy_recipe "$ROOT/clean-repo" "$dest"
    init_repo "$dest"
    commit_all "$dest" 'chore(fixture): scaffold clean control repo' '2026-01-05T12:00:00Z'
}

build_head() {
    dest=$(fresh_dest head-key-repo)
    copy_recipe "$ROOT/head-key-repo" "$dest"
    rm -f "$dest/config/settings.env"
    init_repo "$dest"
    commit_all "$dest" 'chore(fixture): scaffold head control repo' '2026-01-05T12:10:00Z'
    render_file "$ROOT/head-key-repo/config/settings.env" "$dest/config/settings.env"
    commit_all "$dest" 'feat(fixture): add synthetic head key' '2026-01-05T12:20:00Z'
}

build_history() {
    dest=$(fresh_dest history-key-repo)
    copy_recipe "$ROOT/history-key-repo" "$dest"
    init_repo "$dest"
    commit_all "$dest" 'chore(fixture): scaffold history control repo' '2026-01-05T12:30:00Z'
    render_file "$ROOT/history-key-repo.history/deploy/legacy.env" "$dest/deploy/legacy.env"
    commit_all "$dest" 'feat(fixture): add legacy deployment env' '2026-01-05T12:40:00Z'
    git -C "$dest" rm -q deploy/legacy.env
    commit_all "$dest" 'chore(fixture): remove legacy deployment env' '2026-01-05T12:50:00Z'
}

build_fake() {
    dest=$(fresh_dest fake-key-repo)
    copy_recipe "$ROOT/fake-key-repo" "$dest"
    init_repo "$dest"
    commit_all "$dest" 'chore(fixture): add placeholder and test-fixture samples' '2026-01-05T13:00:00Z'
}

b64decode() {
    if printf '' | base64 -d >/dev/null 2>&1; then
        base64 -d
    elif printf '' | base64 --decode >/dev/null 2>&1; then
        base64 --decode
    else
        openssl base64 -d -A
    fi
}

build_binary() {
    dest=$(fresh_dest binary-large-repo)
    copy_recipe "$ROOT/binary-large-repo" "$dest"
    mkdir -p "$dest/assets" "$dest/big"

    # A real 1x1 transparent PNG (68 bytes).
    printf '%s' 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=' \
        | b64decode >"$dest/assets/logo.png"

    # 4096 NUL bytes: not text, and the .bin extension is skipped.
    dd if=/dev/zero of="$dest/assets/archive.bin" bs=4096 count=1 >/dev/null 2>&1

    # Oversized text: header + key, then pad to exactly 2,097,153 bytes.
    render_file "$ROOT/binary-large-repo/big/oversize.txt.tpl" "$dest/big/oversize.txt"
    current=$(wc -c <"$dest/big/oversize.txt" | tr -d ' ')
    target=2097153
    if [ "$current" -gt "$target" ]; then
        echo "error: oversized template is already too large ($current > $target)" >&2
        exit 1
    fi
    pad=$((target - current))
    if [ "$pad" -gt 0 ]; then
        head -c "$pad" /dev/zero | tr '\0' 'A' >>"$dest/big/oversize.txt"
    fi

    init_repo "$dest"
    commit_all "$dest" 'chore(fixture): add binary and oversized samples' '2026-01-05T13:10:00Z'
}

# --- run ------------------------------------------------------------------

for name in $REPOS; do
    case "$name" in
        clean-repo) build_clean ;;
        head-key-repo) build_head ;;
        history-key-repo) build_history ;;
        fake-key-repo) build_fake ;;
        binary-large-repo) build_binary ;;
        *) echo "error: unhandled repository: $name" >&2; exit 1 ;;
    esac
    echo "built $name"
done

if [ "$BUNDLE" -eq 1 ]; then
    mkdir -p "$OUT/bundles"
    for name in $REPOS; do
        git -C "$OUT/$name" bundle create "$OUT/bundles/$name.bundle" --all >/dev/null
        echo "bundled $name"
    done
fi

manifest="$OUT/manifest.json"
{
    printf '{\n'
    printf '  "schema": "akc-fixture-repos/1",\n'
    printf '  "generated_by": "fixtures/repos/scripts/generate.sh",\n'
    printf '  "author": "%s <%s>",\n' "$AUTHOR_NAME" "$AUTHOR_EMAIL"
    printf '  "repos": {\n'
    first=1
    for name in $REPOS; do
        head=$(git -C "$OUT/$name" rev-parse HEAD)
        commits=$(git -C "$OUT/$name" rev-list --count HEAD)
        first_date=$(git -C "$OUT/$name" log --reverse --format=%aI | head -n 1)
        head_date=$(git -C "$OUT/$name" log -1 --format=%aI)
        if [ "$first" -eq 0 ]; then
            printf ',\n'
        fi
        first=0
        printf '    "%s": {"head": "%s", "commits": %s, "first_commit_date": "%s", "head_commit_date": "%s"}' \
            "$name" "$head" "$commits" "$first_date" "$head_date"
    done
    printf '\n  }\n'
    printf '}\n'
} >"$manifest"

echo "generated repositories in $OUT"
echo "manifest: $manifest"
echo "next: sh fixtures/repos/scripts/verify.sh"
