#!/usr/bin/env bash
# How often are the callers ragpilot reports the real ones?
#
#   benchmark/call_accuracy/run.sh <ragpilot binary> [work dir] [-v]
#
# Clones open-source projects at fixed commits, asks the TypeScript compiler
# (with Vue's language tools for components), pyright and rust-analyzer where
# every call goes, indexes the projects into a separate data directory and
# compares. Needs git, node, python3, rust-analyzer, cargo and a running Qdrant;
# the first run takes about an hour to index, later ones only measure.
# rust-analyzer runs the build scripts of the Rust projects and of their
# dependencies.
# The index is reused, so point a new binary at the same work dir to compare.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
BIN=$(realpath "$1")
WORK=$(realpath -m "${2:-${XDG_CACHE_HOME:-$HOME/.cache}/ragpilot-call-accuracy}")
VERBOSE=${3:-}

PROJECTS="
httpx     py https://github.com/encode/httpx      e347fb5e93b91f7cf63a575f595f33db8d90fe20
starlette py https://github.com/encode/starlette  2cbdcfb54fa54032862ba05df12b2921c897118b
flask     py https://github.com/pallets/flask     49943b5a94413a530761350f04e896f76e8d620e
rich      py https://github.com/Textualize/rich   7d1483398facc2a90e7dd247cf5a355980fb2d97
hono      ts https://github.com/honojs/hono       aa9467bcdbb4fc82e2b94c12d6d7cf2692c432d6
h3        ts https://github.com/h3js/h3           ce221eac342d83b63cc7e731f4aac569b9154751
zustand   ts https://github.com/pmndrs/zustand    e76346b36c1e29e4de747996748fda3b22cda6d9
zod       ts https://github.com/colinhacks/zod    e3309646b9165cffa3e0af305d9c01f6167bc2da
vitepress vue https://github.com/vuejs/vitepress  9ef5c7c7c58a90a8de7db6a799c9e8b8e06c257f
slidev    vue https://github.com/slidevjs/slidev  5bbb54da59e6729da04a6e79632f45840879ee9b
ripgrep   rs https://github.com/BurntSushi/ripgrep 3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f
mini-redis rs https://github.com/tokio-rs/mini-redis 3d93b42bc363220f85af4fc9e1bebd35b588a4a3
bat       rs https://github.com/sharkdp/bat       b6818f5a163832963cb0b9ce928c12c41956333a
axum      rs https://github.com/tokio-rs/axum     b04b2988591c79793d964ebdac2b50e88eccc648
"

export RAGPILOT_DATA_DIR="$WORK/data"
mkdir -p "$WORK/repos" "$WORK/truth"
cp "$HERE"/package.json "$HERE"/truth_* "$HERE"/own_packages.js "$WORK/truth/"
[ -d "$WORK/truth/node_modules" ] || npm install --silent --prefix "$WORK/truth"

# Components import `vue`; its types are looked for next to the projects.
ln -sfn "$WORK/truth/node_modules" "$WORK/repos/node_modules"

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
            vue) node --max-old-space-size=6000 "$WORK/truth/truth_vue.js" "$repo" "$WORK/truth/$name.json" ;;
            rs) CARGO_TARGET_DIR="$WORK/target" python3 -I "$WORK/truth/truth_rs.py" "$repo" "$WORK/truth/$name.json" ;;
            py) python3 -I "$WORK/truth/truth_py.py" "$repo" "$WORK/truth/$name.json" ;;
        esac
    fi
    (cd "$repo" && "$BIN" init </dev/null | tail -1)
done <<<"$PROJECTS"

python3 "$HERE/measure.py" "$BIN" "$WORK" "${names[@]}" $VERBOSE
