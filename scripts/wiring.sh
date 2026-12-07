#!/bin/bash
# 任务 12 的检查：核心接到界面上（crates/finyard-app/src/uitest/wire_checks.rs）；
# 任务 13 加了出问题的卡片、确认框、通知条（card_checks.rs，c_ 开头的）；
# 任务 14 加了插件管理（manager_checks.rs，m_ 开头的）；任务 15 加了示例插件（example_checks.rs，e_ 开头的），
# 任务 15 补一轮加了输入框跟着滚、动作没成、字太长不收、不许直接用 TextInput（也在 example_checks.rs）；
# 任务 28 加了最后一行（窄分区的标题栏、列表的滚动条，bar_checks.rs）；
# 任务 21 加了 m_layout_ 那一行（排法文件读不出来、改名也失败、编号太大），每次运行用独有的标记查残留；
# 任务 18 加了 w_call_counts_formal 那一行 5 项；任务 20 加了 w_stall（界面回调那条路的「不读输入」）；任务 19 加了 b_ 开头那一行（big_checks.rs，很大的直角矩形）；任务 23 加了最后一行（排法是管道、设备文件、超大文件，很高的渐变矩形）。检查程序的线程栈设成 8 MB，和真主程序的主线程一样（RUST_MIN_STACK）。不开窗口：
# 第 2 步工序 3 加了最后一行（插件管理的两处确认框，截图在 evidence/step2-03/）。
# 任务 7 的离屏测试窗口加上真的核心、真的插件进程（testkit）。
# 做法同 scripts/lifecycle.sh：编译用后台档，检查程序用 nice（后台档下量时间不准）；
# 一次只跑一项，每项跑完按标记查全系统进程列表，有残留就停下。原始输出在 evidence/step1/wiring-*.txt。
# 用法：scripts/wiring.sh [项 …]    不给就全跑。
#       FINYARD_DUMP=<目录> scripts/wiring.sh    存各种分区状态的图。
set -u
cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"

checks=("$@")
[ ${#checks[@]} -eq 0 ] && checks=(
    w_enable_to_ui w_types_lists_cb w_two_views w_badmsg w_badui w_kill w_hidden_kill w_hang w_stale w_flood w_layout_restore w_theme w_drag_min
    c_hang_card c_problem_cards c_plain_no_color c_confirm_mouse c_confirm_keys c_confirm_other_pane c_confirm_focus
    c_confirm_withdraw c_confirm_two_views c_confirm_busy c_notice_stack c_notice_timing c_notice_passthrough c_notice_quota c_host_notices
    c_confirm_long c_confirm_buttons c_confirm_narrow c_notice_long c_confirm_hang c_confirm_hang_restart c_confirm_answered
    m_first_open m_dropin m_confirm_enable m_no_ask m_stop_restart m_fast m_action_failed m_error_plugin m_hang
    m_unusable m_manifest_single m_theme m_log m_health m_health_rows m_long m_sizes m_overlap m_two_views
    m_killed m_bad_layout m_confirm_log m_footprint m_idle_no_calls m_too_many
    m_row_width m_no_log m_no_dash m_burst m_cramped m_fix_line
    e_first_open e_place e_greet e_name_edges e_burst e_list e_strip e_two_views e_no_view_quiet e_killed
    e_footprint e_sizes e_in_manager e_staged e_clock e_four_colors
    e_fixed_row e_fixed_detail e_fixed_no_stop e_fixed_settings e_fixed_repair
    e_err_notice e_err_other_errors e_err_lifecycle e_err_other_states
    e_field_scroll e_field_scroll_2x e_field_scroll_narrow e_fail_manifest e_fail_gone
    e_too_long e_too_long_once e_too_long_once_2x e_long_ops e_long_set e_long_hint_clears e_long_caller_error e_banned_elements
    w_call_counts_formal w_warn_table c_confirm_danger_only c_pane_enable m_confirm_bound
    w_stall
    m_layout_unreadable m_layout_rename_fails m_layout_big_id
    b_tall_fill b_tall_fill_2x b_tall_border b_tall_border_2x b_wide b_wide_2x b_scroll b_scroll_2x
    m_layout_odd_files b_tall_gradient b_tall_gradient_2x b_tall_gradient_3stops b_tall_gradient_3stops_2x
    e_title_empty e_title_plugin e_list_drag e_list_page e_list_switch
    m_p2p_confirms
    w_layout_slow_disk w_void_rule
)
# 存图：FINYARD_DUMP=<目录> scripts/wiring.sh。只存各种分区状态的图（给人看的，不算检查、不进金样），不跑别的。
if [ -n "${FINYARD_DUMP:-}" ]; then
    mkdir -p "$FINYARD_DUMP" || exit 1
    export FINYARD_DUMP=$(cd "$FINYARD_DUMP" && pwd)
    [ $# -eq 0 ] && checks=(w_dump c_dump m_dump e_dump e_dump_fix1)
fi

# 量时间（50 毫秒）按 F1 的固定条件用发行版构建（协调者 2026-11-14 定）。WIRING_DEBUG=1 用调试构建，只记数不判。
if [ "${WIRING_DEBUG:-0}" = 1 ]; then prof=(); dir=debug; else prof=(--release); dir=release; fi
taskpolicy -b cargo build --offline ${prof[@]+"${prof[@]}"} -p finyard-plugins --bins || exit 1
taskpolicy -b cargo build --offline ${prof[@]+"${prof[@]}"} -p finyard-core --bins || exit 1
# 只给这次的检查程序带上界面的调试信息（按名字找元件），见 crates/finyard-app/build.rs
bin=$(FINYARD_TEST_DEBUG_INFO=1 taskpolicy -b cargo test --offline ${prof[@]+"${prof[@]}"} -p finyard-app --bin finyard --no-run 2>&1 | grep -o "target/$dir/deps/finyard-[0-9a-f]*" | head -1)
[ -x "$bin" ] || { echo "找不到编好的检查程序"; exit 1; }

# e_staged 看 scripts/stage.sh 摆出来的那一套：摆到临时目录，跑完删掉
staged=$(mktemp -d /tmp/finyard-staged.XXXXXX) || exit 1
trap 'rm -rf "$staged"' EXIT
if [[ " ${checks[*]} " == *" e_staged "* ]]; then
    scripts/stage.sh "$staged/dist" >/dev/null || { echo "scripts/stage.sh 失败"; exit 1; }
fi
export FINYARD_STAGED="$staged/dist"

# 这次运行独有的标记：脚本的进程号加时间。检查程序把它放进每个临时目录名，插件进程的命令行里都带着
run="r$$t$(date +%s)"
export FINYARD_WIRING_RUN="$run"
out=evidence/step1
mkdir -p "$out"
fail=0
for c in "${checks[@]}"; do
    echo "== $c"
    case $c in b_*) mod=big_checks ;; c_*) mod=card_checks ;; m_*) mod=manager_checks ;; e_title_*|e_list_drag|e_list_page|e_list_switch) mod=bar_checks ;; e_*) mod=example_checks ;; *) mod=wire_checks ;; esac
    # Slint 每找一次元件就打一行「The use of the ElementHandle API requires…」（任务 15 有一项打了 29 万行）：存证据时滤掉这一行，别的原样留着
    # 查界面线程两轮之间的项都带底噪（Rig::check_gap）：超过 50 毫秒的每一段都跟底噪慢的时段重叠，这一次作废（打 RESULT VOID），
    # 隔 WIRING_VOID_WAIT 秒（默认 600）重跑，最多 4 次（照 scripts/chat-latency.sh）。先看退出码：不是 0 的就是不过，不看有没有 VOID
    for try in 1 2 3 4; do
        RUST_MIN_STACK=8388608 timeout 120 nice -n 10 "$bin" --ignored --exact "uitest::$mod::$c" --test-threads=1 --nocapture 2>&1 \
            | grep -v '^The use of the ElementHandle API requires the presence of debug info' >"$out/wiring-$c.txt"
        rc=${PIPESTATUS[0]}
        [ "$rc" -ne 0 ] && break
        grep -q "RESULT VOID" "$out/wiring-$c.txt" || break
        echo "   第 $try 次作废（负载 $(uptime | sed 's/.*load averages*: //')）：$(grep -o 'RESULT VOID.*' "$out/wiring-$c.txt")"
        if [ $try -eq 4 ]; then echo "!! $c 4 次都作废：机器太忙没量成"; rc=1; break; fi
        sleep "${WIRING_VOID_WAIT:-600}"
    done
    if [ "$rc" -ne 0 ]; then
        echo "!! $c 不过"
        tail -30 "$out/wiring-$c.txt"
        fail=1
    fi
    grep -E "^NOTE .* (RESULT|DUMP|STARTUP)" "$out/wiring-$c.txt"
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
