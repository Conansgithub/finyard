#!/bin/bash
# 第 1 步工序 2 的检查（任务 5 的 10 项，任务 7 按新样子改过：分区四周和之间都是缝宽 divider-width，
# 标题栏按钮是 24 像素的图标按钮；加了 shot、shotcovered 两项；任务 8 加了 presented：E8 最后一行；
# 任务 12 加了 wenable、wkill、whang：F2 那三行在真窗口上的版本，clickfollow：F3「选中跟随点击」，memplug：带两个轻插件的内存；
# 任务 13 加了 wconfirm、wnotice：确认框和通知条在真窗口上的键盘和鼠标；
# 任务 14 加了 wmanager：插件管理在真窗口上点开关、答确认框、换主题，memplug 带上插件管理；
# 任务 15 加了 wexample：示例插件在真窗口上打字、点按钮、看通知条、滚列表；memplug、wkill、whang 换成真的示例插件；
# 任务 16 加了 front：测试窗口开到最前面、不抢焦点，covervoid：被挡住时那一项作废，soak：F2「连开 1 小时」；
# 任务 23 加了 panic：真主程序发行版下发测试命令 panic，看门进程 3 秒内收掉插件；
# 第 2 步收尾加了 wclose：点窗口的关闭按钮是正常退出）。
# 任务 23（C1）：离屏的帧守护只看得到 request_frame 走到了原生请求那一步，看不到 winit 窗口上那一句本身
# （离屏没有 winit 窗口）。那一句由这里的 presented、wkill 守着：删掉它，真窗口上等不到 PRESENTED。每条的原始输出写到 evidence/step1/<检查>.txt。
# 要真窗口：屏幕未锁、目标测试屏可用（名称含 FINYARD_ACCEPT_SCREEN，默认查找「Built-in」即 Mac 内建屏）。离屏检查见 cargo test 与 scripts/check-ui.sh。
# 用法：scripts/accept.sh [检查 …]    不给就全跑（不带 soak，它要 65 分钟：scripts/accept.sh soak）。
# 每条检查有总时限（probe 自己也有），到点算不过。量的期间屏幕锁了、测试窗口被整个挡住了，那条算作废（退出码 3）。
# 编译用后台档；检查程序用 nice，不用后台档（后台档下量时间不准，F1）。
set -u
cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"

checks=("$@")
[ ${#checks[@]} -eq 0 ] && checks=(appear mem firstexec splitdrag focus reopen badlayout single theme resources shot shotcovered presented wenable wkill whang clickfollow memplug wconfirm wnotice wmanager wexample front covervoid panic wclose)

# 任务 12 起主程序要旁边的 finyard-watcher 才起得来；带界面的测试插件是 testkit
taskpolicy -b cargo build -j 4 --release --offline -p finyard-app -p finyard-probe -p finyard-core -p finyard-plugins || exit 1

# 开头先查测量条件，不满足就带说明退出，不出不算数的数。
# 找不到测试屏：退出码 4。屏幕锁着：退出码 3。
# 测试屏用和主程序同一种办法查（probe 自己查 NSScreen 的 localizedName），不要用 system_profiler 或 osascript：
# 没打包的程序看到的是英文名（内建屏叫 Built-in Retina Display），所以默认找 Built-in；
# osascript 看到的是本地化的「内建视网膜显示器」，system_profiler 里叫 Color LCD，都对不上。
timeout 10 target/release/finyard-probe screen
case $? in
    0) ;;
    4) echo "找不到测试屏，见上一行。接上屏幕，或者把 FINYARD_ACCEPT_SCREEN 设成它名字里的几个字后再跑。"; exit 4 ;;
    *) echo "查屏幕失败。"; exit 1 ;;
esac
timeout 10 target/release/finyard-probe preflight /nonexistent /nonexistent >/dev/null
case $? in
    0) ;;
    3) echo "屏幕锁着，不能测量。解锁后再跑。"; exit 3 ;;
    *) echo "查屏幕锁定状态失败。"; exit 1 ;;
esac

tmp=$(mktemp -d /tmp/finyard-accept.XXXXXX)
dist="$tmp/dist"
# 任务 14：主程序、看门进程、内置插件（含插件管理的可执行文件）照 scripts/stage.sh 摆
scripts/stage.sh "$dist" || exit 1
# 带界面的测试插件：probe 装进各自的 FINYARD_HOME/plugins/，不放进内置插件目录
mkdir -p "$dist/testkit"
cp target/release/testkit "$dist/testkit/"
cp -R crates/finyard-plugins/testui "$dist/testkit/testui"
# presented 用的界面文件夹（load-ui 放进分区）
mkdir -p "$dist/plugui"
cp -R crates/finyard-app/tests/plugui/ok-label "$dist/plugui/"
# 收尾：只杀从这次的临时目录里起的进程（按可执行文件的路径核对过），不用 pkill -f
leftovers() {
    ps -axo pid=,command= | awk -v p="$tmp/" 'index($2, p) == 1 {print $1}'
}
cleanup() {
    for pid in $(leftovers); do kill -9 "$pid" 2>/dev/null; done
    rm -rf "$tmp"
}
trap cleanup EXIT

out=evidence/step1
mkdir -p "$out"
fail=0
for c in "${checks[@]}"; do
    # 每条检查的总时限（秒）：比 probe 里各自的时限宽一些，防 probe 自己卡住。
    case $c in
        mem|memplug) limit=120 ;;
        resources) limit=360 ;;
        front|covervoid) limit=240 ;;
        soak) limit=4200 ;;
        *) limit=180 ;;
    esac
    {
        echo "# $c  $(date -u +%Y-%m-%dT%H:%M:%SZ)  $(sw_vers -productVersion)  $(git rev-parse --short HEAD 2>/dev/null)"
        timeout "$limit" nice -n 10 target/release/finyard-probe "$c" "$dist" "$tmp" 2>&1
        rc=$?
        [ $rc -eq 124 ] && echo "结果：不过：超过总时限 ${limit} 秒"
        echo "# 退出码 $rc"
    } | tee "$out/$c.txt"
    rc=$(tail -1 "$out/$c.txt" | awk '{print $3}')
    case $rc in
        0) echo "== ${c}：过" ;;
        3) echo "== ${c}：作废（锁屏或测试窗口被挡住）"; fail=1 ;;
        *) echo "== ${c}：不过"; fail=1 ;;
    esac
    # 每一项跑完，自己起的窗口和插件进程都要没了
    sleep 1
    left=$(leftovers)
    if [ -n "$left" ]; then
        echo "!! ${c} 之后还有这次起的进程：$left"
        fail=1
    fi
done
exit $fail
