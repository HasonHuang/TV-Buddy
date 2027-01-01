#!/usr/bin/env bash
# 本地后端构建入口：先格式化 Rust，再构建。
# 参数透传给 cargo build，例如：scripts/build.sh --release
set -euo pipefail

cd "$(dirname "$0")/.."
cargo fmt --all
exec cargo build "$@"
