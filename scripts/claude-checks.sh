#!/bin/bash
# Claude Code 插件集成检查（使用模拟 `claude`，不开窗口、不产生费用）。
# - 库这一层：crates/finyard-claude 的单元测试、tests/fake.rs、tests/review.rs、tests/review2.rs。
# - 经核心（第 1 步的测试用主程序和看门进程，testkit 的使用方 agentcons 经核心调 agent）：
#   tests/host.rs 的 bye、内存、claude 被强杀后收它的后台进程；tests/p2p.rs 的插件给插件（出字的时间、真 claude 除外，见 claude-latency.sh、claude-real.sh）。
#   一项一项跑，每项跑完按这一项的标记（fyc-p2p-<项>-）查全系统进程列表，有残留就停下。原始输出在 evidence/step2-05/p2p-*.txt。
# 用法：scripts/claude-checks.sh
set -u
cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"
taskpolicy -b cargo build --offline -p finyard-claude --bins --tests || exit 1
# 经核心的那些要测试用主程序、看门进程和 testkit
taskpolicy -b cargo build --offline -p finyard-core --bins --examples || exit 1
taskpolicy -b cargo build --offline -p finyard-plugins --bins || exit 1
fail=0
echo "== 库这一层（单元测试、假 claude）"
timeout 300 nice -n 10 cargo test --offline -p finyard-claude || fail=1
# 项名、所在的测试文件、标记里的名字
for x in "host bye_through_host bye" "host memory_three_convs mem" "host slow_load_through_host slow" \
    "host reap_after_claude_killed reapkill" \
    "p2p through_core core" "p2p plugin_killed killed" "p2p consumer_killed ckilled" \
    "p2p two_consumers two" "p2p login_path_waits path"; do
    set -- $x
    echo "== $2"
    res=$(mktemp /tmp/fy-check.XXXXXX)
    timeout 180 nice -n 10 cargo test --offline -q -p finyard-claude --test "$1" -- --ignored --exact "$2" --nocapture >"$res" 2>&1
    rc=$?
    grep -E '^(test |thread)|RESULT|stop 之后|footprint|panicked|  left|  right' "$res" || true
    [ "$rc" -eq 0 ] || { echo "!! $2 不过"; fail=1; }
    # 跑了 0 项也是退出码 0
    [ "$rc" -eq 0 ] && ! grep -q "test result: ok. 1 passed" "$res" && { echo "!! $2 没跑到（0 项）"; fail=1; }
    rm -f "$res"
    all=$(ps -axo pid=,stat=,command=) || { echo "!! 查进程列表失败，没法验证有没有残留"; exit 1; }
    left=$(echo "$all" | grep -E "fyc-p2p-$3-[0-9]+" | grep -v grep | awk '$2 !~ /Z/')
    [ -n "$left" ] && { echo "!! $2 之后还有带标记的进程："; echo "$left"; exit 1; }
done
# 库这一层留下的：假 claude 和它起的 sleep（库这一层的数据目录是 fyc-<项>-）
left=$(ps -axo pid=,stat=,command= | grep -E 'fake-claude|/fyc-' | grep -v grep | awk '$2 !~ /Z/')
[ -n "$left" ] && { echo "!! 还有进程："; echo "$left"; fail=1; }
exit $fail
