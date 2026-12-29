#!/bin/bash
# finyard GPUI 端到端接受度检查脚本（默认虚拟屏零抢焦点，隔离 FINYARD_HOME）。
#
# 用法：
#   scripts/accept.sh [all|plugins|layout|theme|decl|canvas|memory]
# 环境变量：
#   FINYARD_TEST_DISPLAY   目标测试屏（默认 virtual，优先匹配虚拟屏并保持 focus=false）
#   CARGO_BUILD_JOBS       编译并发数（默认 4）
set -euo pipefail
cd "$(dirname "$0")/.."
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
export FINYARD_TEST_DISPLAY="${FINYARD_TEST_DISPLAY:-virtual}"

scope="${1:-all}"
case "$scope" in
    all|plugins|layout|theme|decl|canvas|memory|agents) ;;
    *)
        echo "用法：scripts/accept.sh [all|plugins|layout|theme|decl|canvas|memory|agents]"
        exit 64
        ;;
esac

echo "== 构建 finyard-probe 与 finyard-fake-acp（CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}）"
cargo build -j "$CARGO_BUILD_JOBS" --release -p finyard-probe -p finyard-fake-acp
export FAKE_ACP_BIN="$(pwd)/target/release/fake-acp"

timeout 15 target/release/finyard-probe screen

tmp=$(mktemp -d /tmp/finyard-accept.XXXXXX)
dist="$tmp/dist"
leftovers() {
    ps -axo pid=,command= | awk -v p="$tmp/" '$2 != "awk" && index($0, p) > 0 {print $1}'
}
cleanup() {
    for pid in $(leftovers); do kill -9 "$pid" 2>/dev/null || true; done
    rm -rf "$tmp"
}
trap cleanup EXIT

echo "== 组装隔离发行目录：$dist"
scripts/stage.sh "$dist" >/dev/null

echo "== 运行虚拟屏零抢焦点端到端验收（scope=${scope}, display=${FINYARD_TEST_DISPLAY}）"
timeout 180 target/release/finyard-probe accept "$dist" "$tmp" "$scope"

for _ in 1 2 3 4 5; do
    left=$(leftovers)
    [ -z "$left" ] && break
    sleep 0.3
done
if [ -n "$left" ]; then
    echo "!! 验收结束后仍检测到残留进程："
    ps -o pid=,ppid=,command= -p "$(echo "$left" | paste -sd, -)" || true
    exit 1
fi
echo "accept.sh：端到端验收通过（0 残留进程）"
