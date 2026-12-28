#!/bin/bash
# 第 2 步工序 4：出字的时间（crates/finyard-claude/tests/p2p.rs 的 delta_latency）。不开窗口。
# 假 claude 每 33 毫秒出一段字，连着 30 秒；量从它写出这一段，到 testkit 的使用方经核心收到含这段字的 delta。目标最长 ≤ 50 毫秒。
# 量法照 scripts/p2p-latency.sh：检查程序不用 nice；同时量底噪（测试用主程序空循环两轮之间），超 50 毫秒这一次作废，
# 隔 10 分钟再试，最多 4 次。每次记下负载。原始输出在 evidence/step2-05/p2p-latency.txt（每次覆盖），汇总在 evidence/step2-05/latency-tries.txt。
set -u
cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"
taskpolicy -b cargo build --offline -p finyard-claude --bins --tests || exit 1
taskpolicy -b cargo build --offline -p finyard-core --bins --examples || exit 1
taskpolicy -b cargo build --offline -p finyard-plugins --bins || exit 1
bin=$(taskpolicy -b cargo test --offline -p finyard-claude --test p2p --no-run 2>&1 | grep -oE 'target/debug/(deps|build/[^/]+/[^/]+/out)/p2p-[0-9a-f]*' | head -1)
[ -x "$bin" ] || { echo "找不到编好的检查程序"; exit 1; }
mkdir -p evidence/step2-05
sum=evidence/step2-05/latency-tries.txt
: >"$sum"
for i in 1 2 3 4; do
    [ $i -gt 1 ] && sleep 600
    load0=$(uptime | sed 's/.*load averages*: //')
    out=$(timeout 150 "$bin" --ignored --exact delta_latency --test-threads=1 --nocapture 2>/dev/null)
    rc=$?
    load1=$(uptime | sed 's/.*load averages*: //')
    res=$(echo "$out" | grep '^RESULT' | sed 's/^RESULT //' | tr '\n' ' ')
    line="第 ${i} 次 $(date +%T)：退出码 ${rc}；负载 前 ${load0} 后 ${load1}；${res}"
    echo "$line" | tee -a "$sum"
    left=$(ps -axo pid=,stat=,command= | grep -E 'fyc-p2p-latency-[0-9]+' | grep -v grep | awk '$2 !~ /Z/')
    [ -n "$left" ] && { echo "!! 之后有残留：$left"; exit 1; }
    if [ $rc -ne 0 ]; then echo "!! 没作废、不过"; exit 1; fi
    case "$res" in *PASS*) echo "过"; exit 0 ;; esac
done
echo "!! 4 次都作废：机器太忙没量成"
exit 2
