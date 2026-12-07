#!/bin/bash
# 编发行版，把能直接跑的一套摆到 <目录>：finyard、finyard-watcher、plugins/（各插件的可执行文件放进自己的 bin/）、samples/hello/（手测用，E11）。
# 摆好以后 <目录>/finyard 能直接跑：内置插件目录就是它旁边的 plugins/（A2）。
# 可执行文件不进仓库（.gitignore 里的 plugins/*/bin/），都在这里摆。
# 用法：scripts/stage.sh <目录>
set -u
cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"
[ $# -eq 1 ] || { echo "用法：scripts/stage.sh <目录>"; exit 64; }
to=$1
taskpolicy -b cargo build --offline --release -p finyard-app --bin finyard -p finyard-core --bin finyard-watcher -p finyard-plugins --bin manager --bin example -p finyard-claude --bin finyard-claude -p finyard-chat --bin finyard-chat || exit 1
mkdir -p "$to" || exit 1
rm -rf "$to/plugins"
cp target/release/finyard target/release/finyard-watcher "$to/" || exit 1
cp -R plugins "$to/plugins" || exit 1
# 仓库里万一有人手放的 bin/，先清掉，只放这次编的
rm -rf "$to"/plugins/*/bin
mkdir -p "$to/plugins/manager/bin"
cp target/release/manager "$to/plugins/manager/bin/manager" || exit 1
mkdir -p "$to/plugins/example/bin"
cp target/release/example "$to/plugins/example/bin/example" || exit 1
# Claude Code 插件（第 2 步工序 4）
mkdir -p "$to/plugins/claude/bin"
cp target/release/finyard-claude "$to/plugins/claude/bin/finyard-claude" || exit 1
# 对话插件（第 2 步工序 5）
mkdir -p "$to/plugins/chat/bin"
cp target/release/finyard-chat "$to/plugins/chat/bin/finyard-chat" || exit 1
# 手测「放进新插件」用的（E11 最后一段）：示例插件的一份拷贝，换了 id、名字和说明。不在内置插件目录里，要人自己拖进插件目录
rm -rf "$to/samples/hello"
mkdir -p "$to/samples" || exit 1
cp -R "$to/plugins/example" "$to/samples/hello" || exit 1
sed -e 's/^id = .*/id = "sample.hello"/' -e 's/^name = .*/name = "打招呼"/' \
    -e 's/^description = .*/description = "示例插件的一份拷贝，拿来试“放进新插件”"/' \
    "$to/plugins/example/plugin.toml" >"$to/samples/hello/plugin.toml" || exit 1
echo "摆好了：$to"
