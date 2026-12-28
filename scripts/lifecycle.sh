#!/bin/bash
# 插件进程生命周期检查（crates/finyard-core/tests/lifecycle.rs）。不开窗口。
# 加了倒数第四、五行；加了倒数第三行；加了倒数第二行；加了倒数第二行（递描述符的通道）；加了最后两行（跟住后代、host.procs，在 tests/track.rs 里，x_ 开头，原始输出在 。
# 一次只跑一项；每项跑完按标记查全系统进程列表，有残留就停下。原始输出在 evidence/step1/lifecycle-*.txt。
# 用法：scripts/lifecycle.sh [项 …]    不给就全跑。
set -u
cd "$(dirname "$0")/.."
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"

checks=("$@")
[ ${#checks[@]} -eq 0 ] && checks=(
    r1_watcher_stops_reading r2a_cancel_before_ready r2b_cancel_at_recover_deadline r3_reap_deadline_inside_round
    kill_plugin_three_times hang_detected kill_host_five_times light_plugin_memory
    normal_quit watcher_killed_then_host_killed first_exec_five_times watcher_never_ready registration_timeout
    root_identity_mismatch multi_reap_shared_deadline known_leak_setsid_after_parent_exit known_leak_watcher_and_host_killed
    flood stall bad_lines stale_messages_dropped fds_at_exec thread_reclaim plugin_log_rotates
    inbox_total_over wrong_version handshake_timeout host_panic_release
    wait_gone_counts_from_trigger unregister_before_reap done_unanswered_watcher_replaced watcher_ready_then_dies_counts_once
    stale_unresponsive_dropped inbox_total_over_queued stopper_retry no_newline_stream expire_when_watcher_dies_midway
    watcher_gave_up_releases_waiting_reap
    done_keeper_stuck_kills_watcher rereg_fail_root_reaped_before_cleanup
    kill_watcher_lock_has_deadline
    v_chan_fd v_chan_full v_chan_race v_chan_dropped v_chan_bye_full v_gate_closed v_watch_closed fds_after_sdk
    x_track_four x_track_four_load x_track_regroup x_track_late_fork x_track_kill_host x_track_keep x_track_nowatch x_track_fail
    x_track_cap x_track_cost x_reap_call x_reap_race x_reap_group
)

taskpolicy -b cargo build --offline -p finyard-plugins --bins || exit 1
# 测试用主程序是 finyard-core 的 example；cargo test --test 不会重编它
taskpolicy -b cargo build --offline -p finyard-core --bins --examples || exit 1
taskpolicy -b cargo build --offline --release -p finyard-plugins --bin testkit || exit 1
# host_panic_release 要发行版的测试用主程序和看门进程（panic = "abort" 只在发行版）
taskpolicy -b cargo build --offline --release -p finyard-core --bins --examples || exit 1
bin=$(taskpolicy -b cargo test --offline -p finyard-core --test lifecycle --no-run 2>&1 | grep -oE 'target/debug/(deps|build/[^/]+/[^/]+/out)/lifecycle-[0-9a-f]*' | head -1)
[ -x "$bin" ] || { echo "找不到编好的检查程序"; exit 1; }
tbin=$(taskpolicy -b cargo test --offline -p finyard-core --test track --no-run 2>&1 | grep -oE 'target/debug/(deps|build/[^/]+/[^/]+/out)/track-[0-9a-f]*' | head -1)
[ -x "$tbin" ] || { echo "找不到编好的跟后代检查程序"; exit 1; }
# 编译用 taskpolicy -b。检查程序本身不用：后台模式下系统会把定时器攒在一起（实测事件晚 100–190 毫秒一批到），
# 量到的时间不算数。改用 nice 降优先级，不抢别的程序的处理器。

fail=0
for c in "${checks[@]}"; do
    echo "== $c"
    # 每项自己有时限；这里再套一个总时限，到点算不过
    # 后台起，记下检查程序自己的进程号：别的 worker 可能同时在跑，残留只查这一次的标记（fyt-<名>-<进程号>-<号>）
    res=$(mktemp /tmp/fy-check.XXXXXX)
    b=$bin
    case "$c" in x_*) b=$tbin ;; esac
    timeout 240 nice -n 10 "$b" --ignored --exact "$c" --test-threads=1 > >(tee "$res") 2>&1 &
    tp=$!
    me=""
    for _ in $(seq 50); do
        me=$(pgrep -P "$tp" | head -1)
        [ -n "$me" ] && break
        kill -0 "$tp" 2>/dev/null || break
        sleep 0.1
    done
    if ! wait "$tp"; then
        echo "!! $c 不过"
        fail=1
    else
        sleep 0.2 # 等 tee 写完
        # 名字写错、筛不到时跑了 0 项也是退出码 0：要看到这一项自己的结果行
        if ! { grep -q "^test $c \.\.\. " "$res" && grep -q "test result: ok. 1 passed" "$res"; }; then
            echo "!! $c 没跑到（0 项）"
            fail=1
        fi
    fi
    rm -f "$res"
    # 没拿到进程号（跑得太快）就照旧查全部标记，宁可多报
    pat='fyt-[a-z0-9-]+-[0-9]+-[0-9]+'
    [ -n "$me" ] && pat="fyt-[a-z0-9-]+-$me-[0-9]+"
    left=$(ps -axo pid=,command= | grep -E "$pat" | grep -v grep)
    if [ -n "$left" ]; then
        echo "!! $c 之后还有带标记的进程："
        echo "$left"
        exit 1
    fi
done
exit $fail
