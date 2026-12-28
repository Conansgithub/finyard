#!/bin/bash
# 第 2 步工序 3：emit 经过核心的时间（crates/finyard-core/tests/p2p.rs 的 emit_latency）。不开窗口。
# 测量时延：测试探针不用 nice、不用 taskpolicy -b；编译照旧用后台档。
# 作废规则：同时量的空循环两轮之间超过 50 毫秒，这一次作废，隔 10 分钟再试，最多 4 次。每次记下负载。
# 没作废、最长还超过 5 毫秒：算不过，马上停。原始输出在 evidence/step1/p2p-latency.txt（每次覆盖），汇总在 evidence/step1/p2p-latency-tries.txt。
set -u
cd "$(dirname "$0")/.."
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
taskpolicy -b cargo build --offline -p finyard-plugins --bins || exit 1
taskpolicy -b cargo build --offline -p finyard-core --bins --examples || exit 1
bin=$(taskpolicy -b cargo test --offline -p finyard-core --test p2p --no-run 2>&1 | grep -oE 'target/debug/(deps|build/[^/]+/[^/]+/out)/p2p-[0-9a-f]*' | head -1)
[ -x "$bin" ] || { echo "找不到编好的检查程序"; exit 1; }
mkdir -p evidence/step1
sum=evidence/step1/p2p-latency-tries.txt
: >"$sum"
for i in 1 2 3 4; do
    [ $i -gt 1 ] && sleep 600
    load0=$(uptime | sed 's/.*load averages*: //')
    timeout 120 "$bin" --ignored --exact emit_latency --test-threads=1 >/tmp/p2p-latency-$$.txt 2>&1
    rc=$?
    load1=$(uptime | sed 's/.*load averages*: //')
    res=$(grep -h 'RESULT' evidence/step1/p2p-latency.txt 2>/dev/null | sed 's/.*RESULT //' | tr '\n' ' ')
    line="第 ${i} 次 $(date +%T)：退出码 ${rc}；负载 前 ${load0} 后 ${load1}；${res}"
    echo "$line" | tee -a "$sum"
    left=$(ps -axo pid=,command= | grep -E 'fyt-latency-[0-9]+-' | grep -v grep)
    [ -n "$left" ] && { echo "!! 之后有残留：$left"; exit 1; }
    if [ $rc -ne 0 ]; then echo "!! 没作废、不过"; exit 1; fi
    case "$res" in *PASS*) echo "过"; exit 0 ;; esac
done
echo "!! 4 次都作废：机器太忙没量成"
exit 2
