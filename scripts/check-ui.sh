#!/bin/bash
# GPUI 时代硬性守卫脚本（零 Slint / 零 GPL / 零 GUI 穿透）：
# 1) 全仓 0 个 .slint 文件、无 third_party/softbuffer 残留；
# 2) cargo tree --workspace 中 0 个 slint / winit / softbuffer 依赖；
# 3) cargo metadata 中 0 个 GPL/AGPL/LGPL-only 外部依赖；
# 4) finyard-shell 零 GUI 依赖（0 个 gpui / gpui-kit）。
set -euo pipefail
cd "$(dirname "$0")/.."
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"

echo "== [1/4] 检查全仓无 .slint 文件与 third_party/softbuffer 残留"
if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    slint_files=$(git ls-files --cached --others --exclude-standard -- '*.slint')
else
    slint_files=$(find . -name '*.slint' -not -path './.git/*' -not -path './target/*' -not -path './sandbox/*' -not -path './dist/*' -not -path './evidence/*')
fi
if [ -n "$slint_files" ]; then
    echo "!! 发现残留 .slint 文件："
    echo "$slint_files"
    exit 1
fi
if [ -e third_party/softbuffer ]; then
    echo "!! 发现残留 third_party/softbuffer 目录"
    exit 1
fi
echo "   通过：0 个 .slint 文件，无 third_party/softbuffer 残留"

echo "== [2/4] 检查工作区依赖树零 slint / winit / softbuffer"
tree_hits=$(cargo tree --workspace | grep -iE '(^|[^a-z0-9_-])(slint|winit|softbuffer)([^a-z0-9_-]|$)' || true)
if [ -n "$tree_hits" ]; then
    echo "!! 工作区依赖树检测到禁用图形依赖："
    echo "$tree_hits"
    exit 1
fi
echo "   通过：cargo tree --workspace 零 slint/winit/softbuffer 命中"

echo "== [3/4] 检查外部依赖零 GPL/AGPL/LGPL-only 许可证"
python3 - <<'PY'
import json, re, subprocess, sys

meta = json.loads(subprocess.check_output(["cargo", "metadata", "--format-version", "1"], text=True))
workspace_ids = set(meta["workspace_members"])
gpl_only = []
missing = []
external_count = 0

def is_gpl_branch(expr: str) -> bool:
    return bool(re.search(r"\b(A|L)?GPL\b", expr, re.IGNORECASE))

for pkg in meta["packages"]:
    if pkg["id"] in workspace_ids:
        continue
    external_count += 1
    lic = (pkg.get("license") or "").strip()
    if not lic:
        missing.append(f'{pkg["name"]}@{pkg["version"]}')
        continue
    # 按顶层 OR / "/" 拆分多许可备选项；仅当全部备选项都含 GPL/AGPL/LGPL 时判定为 GPL-only
    branches = re.split(r"\s+OR\s+|/", lic)
    if branches and all(is_gpl_branch(b) for b in branches):
        gpl_only.append(f'{pkg["name"]}@{pkg["version"]} ({lic})')

print(f"   已扫描外部包：{external_count}，缺失许可证：{len(missing)}，GPL-only：{len(gpl_only)}")
if gpl_only:
    print("!! 检测到 GPL/AGPL/LGPL-only 外部依赖：", ", ".join(gpl_only))
    sys.exit(1)
PY

echo "== [4/4] 检查 finyard-shell 零 GUI 依赖（无 gpui / gpui-kit）"
shell_gui=$(cargo tree -p finyard-shell | grep -iE '(^|[^a-z0-9_-])(gpui|gpui-kit)([^a-z0-9_-]|$)' || true)
if [ -n "$shell_gui" ]; then
    echo "!! finyard-shell 检测到 GUI 依赖穿透："
    echo "$shell_gui"
    exit 1
fi
echo "   通过：finyard-shell 零 GUI 依赖"
echo "check-ui.sh：全部 4 项守卫通过"
