#!/bin/bash
# 第 2 步工序 5 的检查：对话插件、多行输入框、文件夹选择框（crates/finyard-app/src/uitest/chat_checks.rs）。
# 工序 6 修改 C 加了 c_textarea_bytes、c_textarea_narrow、c_draft_kept；对话插件按协议一步步摆的检查在 crates/finyard-chat/tests/flow.rs（cargo test 跑）。
# 不开窗口、不弹真的选择框、不碰系统剪贴板：离屏窗口加真的核心、真的插件进程（对话插件、Claude Code 插件、假 claude）。
# 做法同 scripts/wiring.sh：编译用后台档，检查程序用 nice；一次只跑一项，每项有总时限，跑完按这一次的标记查残留。
# 原始输出在 evidence/step2-06/chat-*.txt。量时间的几项（*_ms）不用 nice，另由 scripts/chat-latency.sh 跑。
# 用法：scripts/chat.sh [项 …]    不给就全跑。
set -u
cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"

checks=("$@")
[ ${#checks[@]} -eq 0 ] && checks=(
    c_sample_light c_sample_dark c_textarea_long c_focus_keys c_textarea_bytes c_textarea_narrow c_draft_kept c_textarea_char_cap
    ch_pick ch_basic ch_permit ch_choice ch_choice_typed ch_queue ch_model ch_rename ch_copy ch_interrupt
    ch_two_panes ch_follow ch_follow_newest ch_killed ch_memory ch_shots_light ch_shots_dark
)
if [ "${WIRING_DEBUG:-0}" = 1 ]; then prof=(); dir=debug; else prof=(--release); dir=release; fi
taskpolicy -b cargo build --offline ${prof[@]+"${prof[@]}"} -p finyard-plugins -p finyard-chat -p finyard-claude --bins || exit 1
taskpolicy -b cargo build --offline ${prof[@]+"${prof[@]}"} -p finyard-core --bins || exit 1
bin=$(FINYARD_TEST_DEBUG_INFO=1 taskpolicy -b cargo test --offline ${prof[@]+"${prof[@]}"} -p finyard-app --bin finyard --no-run 2>&1 | grep -o "target/$dir/deps/finyard-[0-9a-f]*" | head -1)
[ -x "$bin" ] || { echo "找不到编好的检查程序"; exit 1; }

run="r$$t$(date +%s)"
export FINYARD_WIRING_RUN="$run"
out=evidence/step2-06
mkdir -p "$out"
fail=0
for c in "${checks[@]}"; do
    echo "== $c"
    case $c in c_sample_*|c_textarea_*|c_focus_*|c_draft_*) ign=() ;; *) ign=(--ignored) ;; esac
    RUST_MIN_STACK=8388608 timeout "${CHAT_TIMEOUT:-240}" nice -n 10 "$bin" ${ign[@]+"${ign[@]}"} --exact "uitest::chat_checks::$c" --test-threads=1 --nocapture 2>&1 \
        | grep -v '^The use of the ElementHandle API requires the presence of debug info' >"$out/chat-$c.txt"
    if [ "${PIPESTATUS[0]}" -ne 0 ] || ! grep -q "test result: ok. 1 passed" "$out/chat-$c.txt"; then
        echo "!! $c 不过"
        tail -30 "$out/chat-$c.txt"
        fail=1
    fi
    grep -E "^NOTE .* (RESULT|DUMP)|^RESULT" "$out/chat-$c.txt"
    if ! all=$(ps -axo pid=,command=); then
        echo "!! 查进程列表失败，没法验证有没有残留"
        exit 1
    fi
    left=$(echo "$all" | grep -E "fyw-$run-[a-z0-9-]+-[0-9]+" | grep -v grep)
    if [ -n "$left" ]; then
        echo "!! $c 之后还有带标记的进程："
        echo "$left"
        exit 1
    fi
done
exit $fail
