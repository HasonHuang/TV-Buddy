#!/usr/bin/env bash
# 安装仓库级 git hooks：提交前自动检查 Rust 格式。
set -euo pipefail

cd "$(dirname "$0")/.."
git config core.hooksPath .githooks
echo "git hooks 已启用：core.hooksPath=.githooks"
