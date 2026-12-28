#!/bin/bash
# SSH 插件检查用的本机测试服务器（docker/test-sshd/）：127.0.0.1 的 2422（密码、私钥）、2423（只开键盘问答），
# 另一台 finyard-test-sshd-inner 不开端口，经跳板才连得到。
# 用法：scripts/test-sshd.sh up|down|restart
# docker 不在、起不来：退出码 1。要它的检查照这个算不过，不跳过。
set -u
cd "$(dirname "$0")/.."
f=docker/test-sshd/compose.yaml
docker info >/dev/null 2>&1 || { echo "docker 不在或者没起来"; exit 1; }
case "${1:-}" in
    up)
        # 镜像已经有就不编（编要联网下基础镜像和包，先问过再手动编：docker compose -f "$f" build）
        if docker image inspect finyard-test-sshd >/dev/null 2>&1; then
            # 不编、不拉：本机没有的就当起不来
            docker compose -f "$f" up -d --no-build --pull never || exit 1
        else
            echo "没有 finyard-test-sshd 镜像。编它要联网，先问过再跑：docker compose -f $f build"; exit 1
        fi
        # 等 sshd 能连：读得到 SSH 的问候行
        for _ in $(seq 50); do
            if nc -w 1 127.0.0.1 2422 </dev/null 2>/dev/null | head -c 4 | grep -q SSH-; then exit 0; fi
            sleep 0.2
        done
        echo "测试服务器 10 秒内没起来"; exit 1 ;;
    down) docker compose -f "$f" down ;;
    restart) docker compose -f "$f" restart sshd ;;
    *) echo "用法：$0 up|down|restart"; exit 2 ;;
esac
