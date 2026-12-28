#!/bin/bash
# 插件发现与清单检查：目录扫描、清单校验、持久化记录、状态流转与 `host.plugins`（crates/finyard-core/tests/discovery.rs）。不开窗口。
# 做法同 scripts/lifecycle.sh：一次只跑一项；每项跑完按标记查全系统进程列表，有残留就停下。
# 加了倒数第二行；加了最后一行（设置是管道等、确认框核对磁盘上的那一份）。
# 加了插件给插件的检查（crates/finyard-core/tests/p2p.rs，p2p_ 开头的项名），原始输出在 。
# 加了倒数第二行（host.procs 的 reap 算进 16 个）；加了最后一行。
# 原始输出在 evidence/step1/discovery-*.txt。
# 用法：scripts/discovery.sh [项 …]    不给就全跑。
set -u
cd "$(dirname "$0")/.."
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"

checks=("$@")
[ ${#checks[@]} -eq 0 ] && checks=(
    dropin_appears enable_disable_restart disable_persists next_launch builtin_default_enabled
    manifest_errors duplicates a4_cases no_periodic_scan
    permissions host_caps list_and_watch state_since call_overload reply_limits set_theme theme_in_use settings_broken
    fixed_plugin restart_uses_new_manifest
    manifest_pipe manifest_endless settings_unreadable settings_rename_fails settings_save_fails theme_fallback_in_use
    settings_odd_files confirm_copy_reread_disk
    p2p_p3_checks p2p_p3_rule0_gen_end p2p_p4_one_side_gone p2p_pending_sub_ends p2p_outbox_room p2p_bad_strings
    p2p_many_consumers_exit p2p_sdk_backlog p2p_sdk_both_sides p2p_routed_quota p2p_manifest_per_gen
    p2p_call_right_after_hello p2p_peer_follows_running_gen p2p_coord_env_is_stripped
    p2p_procs_busy
    p2p_conn_bytes p2p_conn_err p2p_conn_refused p2p_conn_noreply p2p_conn_lost_reply p2p_conn_reply_fail p2p_conn_gone
    p2p_conn_noreply_sdk_first p2p_conn_quota p2p_conn_lost_serve p2p_conn_late_reply
)

taskpolicy -b cargo build --offline -p finyard-plugins --bins || exit 1
taskpolicy -b cargo build --offline -p finyard-core --bins --examples || exit 1
bin=$(taskpolicy -b cargo test --offline -p finyard-core --test discovery --no-run 2>&1 | grep -oE 'target/debug/(deps|build/[^/]+/[^/]+/out)/discovery-[0-9a-f]*' | head -1)
[ -x "$bin" ] || { echo "找不到编好的检查程序"; exit 1; }
pbin=$(taskpolicy -b cargo test --offline -p finyard-core --test p2p --no-run 2>&1 | grep -oE 'target/debug/(deps|build/[^/]+/[^/]+/out)/p2p-[0-9a-f]*' | head -1)
[ -x "$pbin" ] || { echo "找不到编好的插件给插件检查程序"; exit 1; }
# 检查程序不用 taskpolicy -b（量时间不准，见 lifecycle.sh），用 nice。

fail=0
for c in "${checks[@]}"; do
    echo "== $c"
    # p2p_ 开头的在 tests/p2p.rs 里，项名去掉这个前缀
    case "$c" in
        p2p_*) run=("$pbin" --ignored --exact "${c#p2p_}") ;;
        *) run=("$bin" --ignored --exact "$c") ;;
    esac
    # 后台起，记下检查程序自己的进程号：别的 worker 可能同时在跑，残留只查这一次的标记（fyt-<名>-<进程号>-<号>）
    res=$(mktemp /tmp/fy-check.XXXXXX)
    timeout 240 nice -n 10 "${run[@]}" --test-threads=1 > >(tee "$res") 2>&1 &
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
        if ! { grep -q "^test ${c#p2p_} \.\.\. " "$res" && grep -q "test result: ok. 1 passed" "$res"; }; then
            echo "!! $c 没跑到（0 项）"
            fail=1
        fi
    fi
    rm -f "$res"
    # 没拿到进程号（跑得太快）就照旧查全部标记，宁可多报
    pat='fyt-[a-z0-9-]+-[0-9]+-[0-9]+'
    [ -n "$me" ] && pat="fyt-[a-z0-9-]+-$me-[0-9]+"
    if ! all=$(ps -axo pid=,command=); then
        echo "!! 查进程列表失败，没法验证有没有残留"
        exit 1
    fi
    left=$(echo "$all" | grep -E "$pat" | grep -v grep)
    if [ -n "$left" ]; then
        echo "!! $c 之后还有带标记的进程："
        echo "$left"
        exit 1
    fi
done
exit $fail
