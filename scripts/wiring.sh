#!/bin/bash
# 分层壳层与 GPUI 声明式/画布全量自动化交互套件：
# - crates/finyard-shell 全部纯逻辑单元测试（零 GUI 依赖）
# - crates/finyard-app 全部 #[gpui_kit::test] 交互测试（shell_ui、decl_ui、canvas_ui）
# 用法：scripts/wiring.sh [测试过滤名 …]    不传参数则全量运行。
set -euo pipefail
cd "$(dirname "$0")/.."
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"

if [ $# -gt 0 ]; then
    for target in "$@"; do
        echo "== finyard-app / finyard-shell 过滤运行：$target"
        case "$target" in
            shell_ui|decl_ui|canvas_ui)
                timeout 180 cargo test -j "$CARGO_BUILD_JOBS" -p finyard-app --test "$target"
                ;;
            shell)
                timeout 120 cargo test -j "$CARGO_BUILD_JOBS" -p finyard-shell
                ;;
            *)
                timeout 180 cargo test -j "$CARGO_BUILD_JOBS" -p finyard-shell -p finyard-app "$target"
                ;;
        esac
    done
    echo "wiring.sh：指定测试全部通过"
    exit 0
fi

echo "== [1/4] finyard-shell 全部纯逻辑单元测试"
timeout 120 cargo test -j "$CARGO_BUILD_JOBS" -p finyard-shell

echo "== [2/4] finyard-app shell_ui（GPUI 应用壳与控制协议）"
timeout 180 cargo test -j "$CARGO_BUILD_JOBS" -p finyard-app --test shell_ui

echo "== [3/4] finyard-app decl_ui（23 种声明式组件、IME 防误发与 500 条虚拟化消息流）"
timeout 180 cargo test -j "$CARGO_BUILD_JOBS" -p finyard-app --test decl_ui

echo "== [4/4] finyard-app canvas_ui（共享内存像素画布、零泄漏与焦点/IME/鼠键治理）"
timeout 180 cargo test -j "$CARGO_BUILD_JOBS" -p finyard-app --test canvas_ui

echo "wiring.sh：全部 4 组自动化套件通过"
