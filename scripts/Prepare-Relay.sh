#!/bin/sh
set -eu
bridge_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$bridge_root"
echo '自动检测本机 Codex 安装，无需启动官方桌面，不发送模型请求。'
if [ -x ./codex-relay ]; then
    exec ./codex-relay prepare "$@"
fi
if [ -x target/release/codex-relay ]; then
    exec target/release/codex-relay prepare "$@"
fi
if [ -x target/debug/codex-relay ]; then
    exec target/debug/codex-relay prepare "$@"
fi
exec node "$bridge_root/scripts/cargo-with-memory.mjs" run --locked -- prepare "$@"
