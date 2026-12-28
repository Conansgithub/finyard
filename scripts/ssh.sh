#!/bin/bash
# SSH 插件集成检查（不开窗口），覆盖密码/私钥/agent/跳板/重连/导入等场景。
# 要本机的测试服务器（scripts/test-sshd.sh up）；docker 不在、起不来就算不过，不跳过。
# 做法同 scripts/discovery.sh：一次只跑一项；每项跑完按标记查全系统进程列表，有残留就停下。
# 原始输出在 evidence/step1/ssh-*.txt。
# 用法：scripts/ssh.sh [项 …]    不给就全跑。
set -u
cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"

checks=("$@")
[ ${#checks[@]} -eq 0 ] && checks=(
    s_password s_hostkey s_kbdint s_key s_agent s_jump s_share s_wait_login s_cancel s_resize
    s_reconnect s_idle s_close_remote s_late_shell s_resize_attach s_hosts_file s_import s_mem s_edit s_idle_cap s_exit
)

scripts/test-sshd.sh up || exit 1
taskpolicy -b cargo build --offline -p finyard-plugins --bins || exit 1
taskpolicy -b cargo build --offline -p finyard-core --bins --examples || exit 1
taskpolicy -b cargo build --offline -p finyard-ssh --features testhooks --bins || exit 1
sbin=$(taskpolicy -b cargo test --offline -p finyard-core --test ssh --no-run 2>&1 | grep -oE 'target/debug/(deps|build/[^/]+/[^/]+/out)/ssh-[0-9a-f]*' | head -1)
[ -x "$sbin" ] || { echo "找不到编好的 SSH 检查程序"; exit 1; }
# 检查程序不用 taskpolicy -b（量时间不准，见 lifecycle.sh），用 nice。

fail=0
for c in "${checks[@]}"; do
    echo "== $c"
    run=("$sbin" --ignored --exact "$c")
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
        if ! { grep -q "^test $c \.\.\. " "$res" && grep -q "test result: ok. 1 passed" "$res"; }; then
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
