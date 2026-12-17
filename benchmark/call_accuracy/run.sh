#!/usr/bin/env bash
# How often are the callers ragpilot reports the real ones?
#
#   benchmark/call_accuracy/run.sh <ragpilot binary> [work dir] [-v]
#
# Clones seven open-source projects at fixed commits, asks the TypeScript
# compiler and pyright where every call goes, indexes the projects into a
# separate data directory and compares. Needs git, node, python3 and a running
# Qdrant; the first run takes about half an hour to index, later ones only measure.
# The index is reused, so point a new binary at the same work dir to compare.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
BIN=$(realpath "$1")
WORK=$(realpath -m "${2:-/tmp/ragpilot-call-accuracy}")
VERBOSE=${3:-}

PROJECTS="
httpx     py https://github.com/encode/httpx      e347fb5e93b91f7cf63a575f595f33db8d90fe20
starlette py https://github.com/encode/starlette  2cbdcfb54fa54032862ba05df12b2921c897118b
flask     py https://github.com/pallets/flask     49943b5a94413a530761350f04e896f76e8d620e
rich      py https://github.com/Textualize/rich   7d1483398facc2a90e7dd247cf5a355980fb2d97
hono      ts https://github.com/honojs/hono       aa9467bcdbb4fc82e2b94c12d6d7cf2692c432d6
h3        ts https://github.com/h3js/h3           ce221eac342d83b63cc7e731f4aac569b9154751
zustand   ts https://github.com/pmndrs/zustand    e76346b36c1e29e4de747996748fda3b22cda6d9
"

export RAGPILOT_DATA_DIR="$WORK/data"
mkdir -p "$WORK/repos" "$WORK/truth"
cp "$HERE"/package.json "$HERE"/truth_* "$WORK/truth/"
[ -d "$WORK/truth/node_modules" ] || npm install --silent --prefix "$WORK/truth"

names=()
while read -r name language url commit; do
    [ -n "$name" ] || continue
    names+=("$name")
    repo="$WORK/repos/$name"
    if [ ! -d "$repo" ]; then
        git init -q "$repo"
        git -C "$repo" fetch -q --depth 1 "$url" "$commit"
        git -C "$repo" checkout -q FETCH_HEAD
    fi
    if [ ! -f "$WORK/truth/$name.json" ]; then
        case $language in
            ts) node "$WORK/truth/truth_ts.js" "$repo" "$WORK/truth/$name.json" ;;
            py) python3 -I "$WORK/truth/truth_py.py" "$repo" "$WORK/truth/$name.json" ;;
        esac
    fi
    (cd "$repo" && "$BIN" init </dev/null | tail -1)
done <<<"$PROJECTS"

python3 "$HERE/measure.py" "$BIN" "$WORK" "${names[@]}" $VERBOSE
