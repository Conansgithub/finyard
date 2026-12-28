#!/bin/bash
# 对话界面延迟与大消息流性能检查（GPUI Release + 虚拟屏真窗口零抢焦点探针）：
# 1) Release 模式下测量 500 条消息虚拟化与增量 Markdown 高亮测试耗时；
# 2) 在虚拟屏真窗口（FINYARD_TEST_DISPLAY=virtual）中加载 finyard.chat，测量主题/重绘往返延迟与稳态内存，并校验零抢焦点与 0 残留进程。
# 用法：scripts/chat-latency.sh
set -euo pipefail
cd "$(dirname "$0")/.."
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
export FINYARD_TEST_DISPLAY="${FINYARD_TEST_DISPLAY:-virtual}"

echo "== [1/2] Release 模式 GPUI 大消息流与增量高亮性能验证"
cargo test -j "$CARGO_BUILD_JOBS" --release -p finyard-app --test decl_ui --no-run
t0=$(python3 -c 'import time; print(time.monotonic())')
timeout 120 cargo test -j "$CARGO_BUILD_JOBS" --release -p finyard-app --test decl_ui large_500_message_feed_virtualization_and_theme_switching
timeout 120 cargo test -j "$CARGO_BUILD_JOBS" --release -p finyard-app --test decl_ui feed_incremental_append_markdown_syntect_cache_and_selection_copy
elapsed=$(python3 -c "import time; print(f'{(time.monotonic() - $t0):.2f}s')")
echo "   Release 500 条虚拟化 + 增量 Markdown 测试运行耗时：$elapsed"

echo "== [2/2] 虚拟屏真窗口 finyard.chat 响应延迟探针（FINYARD_TEST_DISPLAY=${FINYARD_TEST_DISPLAY}）"
cargo build -j "$CARGO_BUILD_JOBS" --release -p finyard-probe

tmp=$(mktemp -d /tmp/finyard-chatlat.XXXXXX)
leftovers() {
    ps -axo pid=,command= | awk -v p="$tmp/" '$2 != "awk" && index($0, p) > 0 {print $1}'
}
cleanup() {
    for pid in $(leftovers); do kill -9 "$pid" 2>/dev/null || true; done
    rm -rf "$tmp"
}
trap cleanup EXIT

scripts/stage.sh "$tmp/dist" >/dev/null
timeout 120 target/release/finyard-probe chat-latency "$tmp/dist" "$tmp"
for _ in 1 2 3 4 5; do
    left=$(leftovers)
    [ -z "$left" ] && break
    sleep 0.3
done
if [ -n "$left" ]; then
    echo "!! chat-latency 结束后仍有残留进程："
    ps -o pid=,ppid=,command= -p "$(echo "$left" | paste -sd, -)" || true
    exit 1
fi
echo "chat-latency.sh：全部通过（0 残留进程）"
