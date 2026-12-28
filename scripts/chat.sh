#!/bin/bash
# 对话插件与 GPUI 声明式消息流交互验收：
# 1) crates/finyard-app/tests/decl_ui.rs 全部对话/多行输入框/IME/离树草稿/Markdown/500 条虚拟化测试；
# 2) crates/finyard-chat 全部单元与协议交互测试。
# 用法：scripts/chat.sh [测试过滤名]
set -euo pipefail
cd "$(dirname "$0")/.."
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"

filter=("$@")

echo "== [1/2] finyard-app decl_ui（GPUI 对话流、多行输入 IME、Markdown 高亮与 500 条虚拟化）"
timeout 180 cargo test -j "$CARGO_BUILD_JOBS" -p finyard-app --test decl_ui ${filter[@]+"${filter[@]}"}

echo "== [2/2] finyard-chat 单元与协议测试"
timeout 180 cargo test -j "$CARGO_BUILD_JOBS" -p finyard-chat ${filter[@]+"${filter[@]}"}

echo "chat.sh：对话套件全部通过"
