#!/bin/bash
# 查界面文件守不守 E9 的规矩：先跑 ui-check 自己的测试（合规的文件不报、每种违反都报），
# 再查 crates/finyard-app/ui/ 下的正式界面文件和内置插件管理、示例插件的界面文件（plugins/manager/ui/、plugins/example/ui/、plugins/chat/ui/），有一处违反就失败。
# 不开窗口。每一步有总时限，到点算失败。
set -u
cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"
timeout 600 cargo build --offline -q -p finyard-app --bin ui-check || { echo "构建 ui-check 失败"; exit 1; }
timeout 600 cargo test --offline -q -p finyard-app --bin ui-check || { echo "ui-check 自己的测试不过"; exit 1; }
timeout 60 target/debug/ui-check crates/finyard-app/ui plugins/manager/ui plugins/example/ui plugins/chat/ui
