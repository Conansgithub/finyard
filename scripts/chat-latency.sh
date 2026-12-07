#!/bin/bash
# 第 2 步工序 5 量时间的几项（crates/finyard-app/src/uitest/chat_checks.rs 的 ch_latency、ch_big）。不开窗口。
# 检查程序不用 nice、不用 taskpolicy -b；编译照旧用后台档。作废规则照 scripts/p2p-latency.sh：
# 同时量的底噪（另一个线程每 4 毫秒醒一次，两次之间）超过 50 毫秒，这一次作废，隔 10 分钟再试，最多 4 次。每次记下负载。
# 原始输出在 evidence/step2-06/chat-<项>.txt（每次覆盖），汇总在 evidence/step2-06/latency-tries.txt。
# 用法：scripts/chat-latency.sh [项 …]    不给就是 ch_latency ch_big。
set -u
cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"
checks=("$@")
[ ${#checks[@]} -eq 0 ] && checks=(ch_latency ch_big)
taskpolicy -b cargo build --offline --release -p finyard-plugins -p finyard-chat -p finyard-claude --bins || exit 1
taskpolicy -b cargo build --offline --release -p finyard-core --bins || exit 1
bin=$(FINYARD_TEST_DEBUG_INFO=1 taskpolicy -b cargo test --offline --release -p finyard-app --bin finyard --no-run 2>&1 | grep -o "target/release/deps/finyard-[0-9a-f]*" | head -1)
[ -x "$bin" ] || { echo "找不到编好的检查程序"; exit 1; }
out=evidence/step2-06
mkdir -p "$out"
sum=$out/latency-tries.txt
: >"$sum"
fail=0
for c in "${checks[@]}"; do
    run="r$$t$(date +%s)"
    export FINYARD_WIRING_RUN="$run"
    for i in 1 2 3 4; do
        [ $i -gt 1 ] && sleep 600
        load0=$(uptime | sed 's/.*load averages*: //')
        RUST_MIN_STACK=8388608 timeout 300 "$bin" --ignored --exact "uitest::chat_checks::$c" --test-threads=1 --nocapture 2>&1 \
            | grep -v '^The use of the ElementHandle API requires the presence of debug info' >"$out/chat-$c.txt"
        rc=${PIPESTATUS[0]}
        load1=$(uptime | sed 's/.*load averages*: //')
        res=$(grep 'RESULT' "$out/chat-$c.txt" | sed 's/^NOTE [0-9.]* RESULT //' | tr '\n' ' ')
        line="$c 第 ${i} 次 $(date +%T)：退出码 ${rc}；负载 前 ${load0} 后 ${load1}；${res}"
        echo "$line" | tee -a "$sum"
        left=$(ps -axo pid=,command= | grep -E "fyw-$run-[a-z0-9-]+-[0-9]+" | grep -v grep)
        [ -n "$left" ] && { echo "!! 之后有残留：$left"; exit 1; }
        if [ $rc -ne 0 ]; then echo "!! $c 不过"; tail -20 "$out/chat-$c.txt"; fail=1; break; fi
        case "$res" in *PASS*) echo "$c 过"; break ;; esac
        [ $i -eq 4 ] && { echo "!! $c 4 次都作废：机器太忙没量成"; fail=2; }
    done
done
exit $fail
