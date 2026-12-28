#!/bin/bash
# 真实 `claude` 集成测试脚本（crates/finyard-claude/tests/real.rs，需要可用账号并会产生少量费用）。
# 每项执行前后均校验用户 `~/.claude/` 配置文件哈希确保零侵入，并累加每次花费，达到预算上限即停止（退出码 3）。
# 可选环境变量：
#   FINYARD_REAL_CLAUDE_MODEL      测试主模型（默认 claude-haiku-4-5）
#   FINYARD_REAL_CLAUDE_ALT_MODEL  换模型测试目标模型（默认 claude-sonnet-4-5）
#   FINYARD_USAGE_LOG              可选，若指定本地代理 usage.jsonl 路径并配合 FINYARD_BLOCKED_PROVIDER，可做额外路由校验
#   FINYARD_BLOCKED_PROVIDER       可选，配合 FINYARD_USAGE_LOG 拦截不允许命中的供应商名
# 用法：scripts/claude-real.sh [项 …]    不传参数时依次运行全部 real.rs 项（不含 p2p、p2p_reap）
set -u
cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"
items=("$@")
[ ${#items[@]} -eq 0 ] && items=(r1_basic r2_permit r3_choice r4_interrupt r5_model r6_background r7_sigterm_resume r8_two_blocks r9_cost_after_kill)
ev=evidence/step2-04
mkdir -p "$ev"
tmp=$(mktemp -d)
taskpolicy -b cargo build --offline -p finyard-claude --tests --bins || exit 1
case " ${items[*]} " in *" p2p "*|*" p2p_reap "*)
    taskpolicy -b cargo build --offline -p finyard-core --bins --examples || exit 1
    taskpolicy -b cargo build --offline -p finyard-plugins --bins || exit 1 ;;
esac
limit=1
case " ${items[*]} " in *" p2p "*|*" p2p_reap "*) limit=0.2 ;; esac

fp() {
    python3 -I - "$1" <<'PY'
import hashlib, json, os, sys
H = os.path.expanduser("~")
L = [".claude/settings.json", ".claude/settings.local.json", ".claude/CLAUDE.md", ".claude/RTK.md",
     ".claude/keybindings.json", ".claude/agents", ".claude/skills", ".claude/hooks", ".claude/commands",
     ".claude/plugins/installed_plugins.json", ".claude/plugins/known_marketplaces.json", ".claude/plugins/config.json"]
out = {}
def walk(p):
    if os.path.isdir(p):
        for e in sorted(os.listdir(p)):
            walk(os.path.join(p, e))
    elif os.path.isfile(p):
        out[p] = hashlib.sha256(open(p, "rb").read()).hexdigest()
for r in L:
    walk(os.path.join(H, r))
json.dump(out, open(sys.argv[1], "w"))
PY
}

usage() { # 开始 结束（unix 秒） [证据文件]
    [ -n "${FINYARD_USAGE_LOG:-}" ] && [ -n "${FINYARD_BLOCKED_PROVIDER:-}" ] || return 0
    tail -n 30000 "$FINYARD_USAGE_LOG" | jq -c '{t,model,provider,session,native_session}' 2>/dev/null | python3 -I -c '
import sys, json, datetime, re, os
a, b = float(sys.argv[1]), float(sys.argv[2])
blocked = os.environ.get("FINYARD_BLOCKED_PROVIDER", "")
try:
    sess = set(re.findall(r"\"session_id\":\"([0-9a-f-]{36})\"", open(sys.argv[3]).read()))
except (IndexError, OSError):
    sess = None
n, ours = {}, {}
for l in sys.stdin:
    v = json.loads(l)
    try:
        t = datetime.datetime.fromisoformat(v["t"]).timestamp()
    except Exception:
        continue
    if a <= t <= b:
        k = (v.get("model") or "", v.get("provider") or "")
        n[k] = n.get(k, 0) + 1
        if sess and (v.get("session") in sess or v.get("native_session") in sess):
            ours[k] = ours.get(k, 0) + 1
show = lambda d: {f"{k[0]}@{k[1]}": c for k, c in sorted(d.items())}
print("usage 日志这段时间：", show(n))
if sess is None:
    bad = {k: c for k, c in n.items() if k[1] == blocked}
else:
    print(f"其中这一项自己的 {len(sess)} 个对话：", show(ours))
    if not ours:
        print("!! 自己的对话在 usage 日志里一条都没对上，无法核对")
        sys.exit(3)
    bad = {k: c for k, c in ours.items() if k[1] == blocked}
sys.exit(3 if bad else 0)
' "$@"
}

cost() { # 证据文件里每个会话的累计花费取最大，再相加
    python3 -I -c '
import sys, json
best = {}
for l in open(sys.argv[1]):
    if "\"type\":\"result\"" not in l or not l.split(" ", 2)[1:2] == ["<"]: continue
    v = json.loads(l[l.find("{"):])
    s = v.get("session_id"); best[s] = max(best.get(s, 0), v.get("total_cost_usd") or 0)
print(round(sum(best.values()), 6))' "$1"
}

ls "$HOME/.claude/projects" > "$tmp/projects-before.txt" 2>/dev/null || : > "$tmp/projects-before.txt"
total=0
for it in "${items[@]}"; do
    echo "== $it"
    fp "$tmp/fp-a.json"
    a=$(date +%s)
    if [ "$it" = p2p ]; then test=(--test p2p -- --ignored --exact real_through_core); else test=(--test real -- --ignored --exact "$it"); fi
    timeout 200 nice -n 10 cargo test --offline -q -p finyard-claude "${test[@]}" --nocapture 2>&1 \
        | grep -vE '^\[plugin\] (不认识|claude 起来|对话 .*(SIGTERM|退了))' | grep -vE '^\s*$' | tail -25
    rc=${PIPESTATUS[0]}
    b=$(date +%s)
    sleep 2
    fp "$tmp/fp-b.json"
    if cmp -s "$tmp/fp-a.json" "$tmp/fp-b.json"; then echo "指纹：$(python3 -I -c 'import json,sys;print(len(json.load(open(sys.argv[1]))))' "$tmp/fp-a.json") 个文件，前后一样"; else echo "!! 指纹变了"; exit 3; fi
    name=$(echo "$it" | sed -E 's/^r[0-9]+_//; s/sigterm_resume/resume/; s/stdin_close_resume/resume-stdin/; s/two_blocks/twoblocks/; s/cost_after_kill/cost/')
    case "$it" in p2p*) mine=() ;; *) mine=("$ev/real-$name.txt") ;; esac
    usage "$a" "$((b + 5))" ${mine[@]+"${mine[@]}"} || { echo "!! $it 路由校验未通过"; exit 3; }
    if [ "$it" = p2p ] || [ "$it" = p2p_reap ]; then
        f=evidence/step2-05/p2p-real.txt
        [ "$it" = p2p_reap ] && f=evidence/step2-05/p2p-real-reap.txt
        c=$(grep -o '\\\?"total_usd\\\?":[0-9.e-]*' "$f" | grep -o '[0-9.e-]*$' | sort -g | tail -1)
        c=${c:-0}
    else
        c=$(cost "$ev/real-$name.txt" 2>/dev/null || echo 0)
    fi
    total=$(python3 -I -c "print(round($total + $c, 6))")
    echo "花费：这一项 \$${c}，累计 \$${total}"
    [ "$rc" -eq 0 ] || echo "!! $it 不过（退出码 ${rc}）"
    python3 -I -c "import sys; sys.exit(0 if $total < $limit else 3)" || { echo "!! 到 $limit 美元了"; exit 3; }
done
ls "$HOME/.claude/projects" > "$tmp/projects-after.txt" 2>/dev/null || : > "$tmp/projects-after.txt"
echo "~/.claude/projects/ 新建的目录："
comm -13 "$tmp/projects-before.txt" "$tmp/projects-after.txt"
rm -rf "$tmp"
