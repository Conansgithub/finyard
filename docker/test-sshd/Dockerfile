# 仅供本机开发测试的 SSH 服务器（不要连真实服务器）。
# 构建并启动：docker compose -f docker/test-sshd/compose.yaml up -d --build
FROM debian:trixie-slim

RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      openssh-server vim htop tmux less procps microsocks tinyproxy lrzsz \
 && rm -rf /var/lib/apt/lists/* \
 && mkdir -p /run/sshd \
 && echo 'LANG=C.UTF-8' > /etc/default/locale

# 测试账号。密码仅用于仅绑定 127.0.0.1 的本机测试容器。
ARG TEST_PASSWORD=finyard-test-pw
RUN useradd --create-home --shell /bin/bash tester \
 && echo "tester:${TEST_PASSWORD}" | chpasswd \
 && useradd --create-home --shell /bin/bash restricted \
 && echo "restricted:${TEST_PASSWORD}" | chpasswd \
 && printf 'PasswordAuthentication yes\nPermitRootLogin no\n' > /etc/ssh/sshd_config.d/10-test.conf

RUN printf 'Match User restricted\n    AllowTcpForwarding no\nMatch all\n' > /etc/ssh/sshd_config.d/20-forward-test.conf
COPY tinyproxy-test.conf /etc/tinyproxy-test.conf
RUN cp /etc/tinyproxy-test.conf /etc/tinyproxy-auth-test.conf \
 && printf 'BasicAuth proxy-user proxy-pass\n' >> /etc/tinyproxy-auth-test.conf

# 第二个 sshd（容器内 2200 端口）：关闭密码登录、只开 keyboard-interactive，用于测试认证回退。
RUN printf '%s\n' 'Port 2200' 'HostKey /etc/ssh/ssh_host_ed25519_key' 'HostKey /etc/ssh/ssh_host_rsa_key' \
      'HostKey /etc/ssh/ssh_host_ecdsa_key' 'UsePAM yes' 'PasswordAuthentication no' \
      'KbdInteractiveAuthentication yes' 'PidFile /run/sshd-ki.pid' > /etc/ssh/sshd_config_ki

COPY --chown=tester:tester testdata/ /home/tester/testdata/
RUN chmod +x /home/tester/testdata/*.sh

EXPOSE 22
CMD ["sh", "-c", "/usr/sbin/sshd -f /etc/ssh/sshd_config_ki && exec /usr/sbin/sshd -D -e"]
