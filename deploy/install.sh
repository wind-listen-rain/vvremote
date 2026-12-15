#!/bin/sh
# vv远程 会合服务器（vv-server）一键安装脚本。适用于带 systemd 的 64 位 Linux 云主机。
#
# 用法（把 vv-server 和本脚本放在同一个文件夹里，用 root 运行）：
#   sudo sh install.sh            安装或升级，并显示服务器地址和访问密钥
#   sudo sh install.sh uninstall  卸载（保留 /etc/vv-server 和 /var/lib/vv-server 里的密钥）
#
# 可用环境变量调整端口：
#   VV_PORT=7843             会合服务端口（TCP 和 UDP 都用这个号）
#   VV_RELAY_PORTS=7900-7999 中转用的 UDP 端口段（每个进行中的中转连接占 2 个端口）
set -eu

PORT="${VV_PORT:-7843}"
RELAY_PORTS="${VV_RELAY_PORTS:-7900-7999}"
BIN=/usr/local/bin/vv-server
CONF_DIR=/etc/vv-server
DATA_DIR=/var/lib/vv-server
UNIT=/etc/systemd/system/vv-server.service
SVC_USER=vv-server

if [ "$(id -u)" != 0 ]; then
    echo "请用 root 运行：sudo sh install.sh" >&2
    exit 1
fi
if ! command -v systemctl >/dev/null 2>&1; then
    echo "这台机器没有 systemd，本脚本不适用。可以直接运行 ./vv-server --help 手动启动。" >&2
    exit 1
fi

if [ "${1:-}" = uninstall ]; then
    systemctl disable --now vv-server 2>/dev/null || true
    rm -f "$UNIT" "$BIN"
    systemctl daemon-reload
    echo "已卸载 vv-server。密钥文件仍保留在 $CONF_DIR 和 $DATA_DIR，不需要的话可以手动删除。"
    exit 0
fi

SRC_DIR=$(cd "$(dirname "$0")" && pwd)
if [ ! -f "$SRC_DIR/vv-server" ]; then
    echo "在 $SRC_DIR 里没有找到 vv-server，请把它和本脚本放在同一个文件夹。" >&2
    exit 1
fi

# 先停掉旧版本，再覆盖程序文件。
systemctl stop vv-server 2>/dev/null || true
install -m 755 "$SRC_DIR/vv-server" "$BIN"

# 专用的无登录权限用户，服务不以 root 身份运行。
if ! id "$SVC_USER" >/dev/null 2>&1; then
    NOLOGIN=$(command -v nologin || echo /bin/false)
    useradd --system --no-create-home --shell "$NOLOGIN" "$SVC_USER"
fi

mkdir -p "$CONF_DIR" "$DATA_DIR"
chown "$SVC_USER":"$SVC_USER" "$DATA_DIR"
chmod 700 "$DATA_DIR"

# 访问密钥：第一次安装时随机生成，之后升级沿用原来的。
if [ ! -f "$CONF_DIR/env" ]; then
    KEY=$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' | cut -c1-24)
    (umask 077 && printf 'VV_ACCESS_KEY=%s\n' "$KEY" > "$CONF_DIR/env")
fi
chown root:"$SVC_USER" "$CONF_DIR/env"
chmod 640 "$CONF_DIR/env"

cat > "$UNIT" <<EOF
[Unit]
Description=vv远程 会合服务器 (vv-server)
After=network-online.target
Wants=network-online.target

[Service]
User=$SVC_USER
Group=$SVC_USER
EnvironmentFile=$CONF_DIR/env
ExecStart=$BIN --bind 0.0.0.0:$PORT --reflect-bind 0.0.0.0:$PORT --secret-file $DATA_DIR/server.secret --relay-ports $RELAY_PORTS
Restart=always
RestartSec=3
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadWritePaths=$DATA_DIR
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable vv-server >/dev/null 2>&1
systemctl restart vv-server
sleep 2

if ! systemctl is-active --quiet vv-server; then
    echo "vv-server 没有启动成功，最近的日志：" >&2
    journalctl -u vv-server -n 30 --no-pager >&2 || true
    exit 1
fi

KEY=$(sed -n 's/^VV_ACCESS_KEY=//p' "$CONF_DIR/env")
# 尽力查一下公网地址，只为了把结果显示得更直接；查不到不影响安装。
PUBLIC_IP=$(curl -fsS --max-time 5 https://api.ipify.org 2>/dev/null || true)
[ -n "$PUBLIC_IP" ] || PUBLIC_IP="<这台服务器的公网 IP>"

cat <<EOF

vv-server 已安装并启动，开机会自动运行。

  在 vv远程 里填写：
    服务器地址：http://$PUBLIC_IP:$PORT
    访问密钥：  $KEY

  还需要你做一件事：在云服务商的「安全组 / 防火墙」里放行这些端口（入方向）：
    TCP $PORT
    UDP $PORT
    UDP $RELAY_PORTS

  常用命令：
    查看状态  systemctl status vv-server
    查看日志  journalctl -u vv-server -f
    卸载      sudo sh install.sh uninstall
EOF
