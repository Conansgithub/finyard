#!/bin/bash
# 编译发行版并组装可直接运行的完整目录 <目录>：
# finyard（GPUI + GPUI Kit 主程序）、finyard-watcher、finyard-mcp、
# plugins/（9 个内置进程插件 + 2 个内置主题）、samples/hello/（拖入用户插件示例）。
# 用法：scripts/stage.sh <目录>
set -euo pipefail
cd "$(dirname "$0")/.."
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
[ $# -eq 1 ] || { echo "用法：scripts/stage.sh <目录>"; exit 64; }

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
to=$1

taskpolicy -b cargo build -j "$CARGO_BUILD_JOBS" --release \
    -p finyard-app --bin finyard \
    -p finyard-core --bin finyard-watcher \
    -p finyard-plugins --bin manager --bin example \
    -p finyard-claude --bin finyard-claude \
    -p finyard-chat --bin finyard-chat \
    -p finyard-term --bin finyard-term \
    -p finyard-ssh --bin finyard-ssh \
    -p finyard-acp --bin finyard-acp \
    -p finyard-workspaces --bin finyard-workspaces \
    -p finyard-needs --bin finyard-needs --bin finyard-mcp

mkdir -p "$to"
rm -rf "$to/plugins"
# finyard-mcp（协调工具桥，外部代理起它）放在主程序旁边：外部代理插件从自己的文件夹往上两层即可定位
cp target/release/finyard target/release/finyard-watcher target/release/finyard-mcp "$to/"
cp -R plugins "$to/plugins"
# 清理可能残留的旧二进制，仅放置本次编译产物
rm -rf "$to"/plugins/*/bin

mkdir -p "$to/plugins/manager/bin"
cp target/release/manager "$to/plugins/manager/bin/manager"
mkdir -p "$to/plugins/example/bin"
cp target/release/example "$to/plugins/example/bin/example"
mkdir -p "$to/plugins/claude/bin"
cp target/release/finyard-claude "$to/plugins/claude/bin/finyard-claude"
mkdir -p "$to/plugins/chat/bin"
cp target/release/finyard-chat "$to/plugins/chat/bin/finyard-chat"
mkdir -p "$to/plugins/term/bin"
cp target/release/finyard-term "$to/plugins/term/bin/finyard-term"
mkdir -p "$to/plugins/ssh/bin"
cp target/release/finyard-ssh "$to/plugins/ssh/bin/finyard-ssh"
for p in acp workspaces needs; do
    mkdir -p "$to/plugins/$p/bin"
    cp "target/release/finyard-$p" "$to/plugins/$p/bin/finyard-$p"
done

# 手测“放入新插件”示例：基于 example 替换 id、名称与说明
rm -rf "$to/samples/hello"
mkdir -p "$to/samples"
cp -R "$to/plugins/example" "$to/samples/hello"
sed -e 's/^id = .*/id = "sample.hello"/' \
    -e 's/^name = .*/name = "打招呼"/' \
    -e 's/^description = .*/description = "示例插件的一份拷贝，拿来试“放进新插件”"/' \
    "$to/plugins/example/plugin.toml" >"$to/samples/hello/plugin.toml"

echo "摆好了：$to"
