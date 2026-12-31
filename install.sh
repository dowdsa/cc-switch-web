#!/usr/bin/env bash
# CC Switch Web 一键安装：下载最新 release、按 0.0.0.0 监听安装、注册 systemd
# 开机自启；自动创建 admin 账号（随机密码），并打印账号、密码、IP 和端口。
#
#   curl -fsSL https://raw.githubusercontent.com/dowdsa/cc-switch-web/main/install.sh | sudo bash
#   wget -qO-  https://raw.githubusercontent.com/dowdsa/cc-switch-web/main/install.sh | sudo bash
#
# 环境变量（可选）:
#   PORT=8787            监听端口
#   HOST=0.0.0.0         监听地址（默认 0.0.0.0）
#   CCSWITCH_WEB_USER=root  服务运行用户（决定管理谁的 ~/.claude 等配置）
#   INSTALL_DIR=/opt/cc-switch
set -euo pipefail

REPO="dowdsa/cc-switch-web"
PORT="${PORT:-8787}"
HOST="${HOST:-0.0.0.0}"
INSTALL_DIR="${INSTALL_DIR:-/opt/cc-switch}"
SERVICE_NAME="cc-switch-web"
SERVICE_USER="${CCSWITCH_WEB_USER:-root}"

info() { printf '\033[1;34m[install]\033[0m %s\n' "$*"; }
fail() { printf '\033[1;31m[install]\033[0m %s\n' "$*" >&2; exit 1; }

[ "$(id -u)" -eq 0 ] || fail "请用 root 或 sudo 运行"

command -v systemctl >/dev/null 2>&1 || fail "需要 systemd"
id "$SERVICE_USER" >/dev/null 2>&1 || fail "用户不存在: $SERVICE_USER"
SERVICE_GROUP="$(id -gn "$SERVICE_USER")"
SERVICE_HOME="$(getent passwd "$SERVICE_USER" | cut -d: -f6)"
[ -n "$SERVICE_HOME" ] || fail "无法获取用户 $SERVICE_USER 的主目录"

case "$(uname -m)" in
  x86_64|amd64) ARCH=amd64 ;;
  aarch64|arm64) ARCH=arm64 ;;
  *) fail "不支持的架构: $(uname -m)（仅 amd64 / arm64）" ;;
esac

SERVER_IP="$(hostname -I 2>/dev/null | awk '{print $1}')"
SERVER_IP="${SERVER_IP:-127.0.0.1}"
ALLOWED_ORIGINS="http://$SERVER_IP:$PORT"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
cd "$WORK"

info "下载最新 release 清单"
BASE="https://github.com/$REPO/releases/latest/download"
curl -fsSL --retry 3 --retry-delay 2 -o SHA256SUMS "$BASE/SHA256SUMS" || fail "下载 SHA256SUMS 失败"
PKG="$(grep -oE "cc-switch-web-v[0-9.]+-linux-$ARCH\.tar\.gz" SHA256SUMS | head -1)"
[ -n "$PKG" ] || fail "清单里没有 $ARCH 包"
info "下载 $PKG"
curl -fsSL --retry 3 --retry-delay 2 -O "$BASE/$PKG" || fail "下载 $PKG 失败"
sha256sum -c SHA256SUMS --ignore-missing

info "解包安装到 $INSTALL_DIR"
tar -xzf "$PKG"
cd "$(find . -maxdepth 1 -type d -name 'cc-switch-web-v*' | head -1)"
install -d -m 0755 "$INSTALL_DIR"
install -m 0755 cc-switch "$INSTALL_DIR/cc-switch"
rm -rf "$INSTALL_DIR/dist-web" "$INSTALL_DIR/dist-web.embedded"
[ -d dist-web ] && cp -a dist-web "$INSTALL_DIR/dist-web" || true

cat > "/etc/$SERVICE_NAME.env" <<EOF
HOME=$SERVICE_HOME
RUST_LOG=info
CC_SWITCH_WEB_HOST=$HOST
CC_SWITCH_WEB_PORT=$PORT
CC_SWITCH_WEB_ALLOWED_ORIGINS=$ALLOWED_ORIGINS
CC_SWITCH_WEB_COOKIE_SECURE=auto
EOF
chmod 0640 "/etc/$SERVICE_NAME.env"
chown root:"$SERVICE_GROUP" "/etc/$SERVICE_NAME.env"

cat > "/etc/systemd/system/$SERVICE_NAME.service" <<EOF
[Unit]
Description=CC Switch Web
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=$SERVICE_USER
Group=$SERVICE_GROUP
EnvironmentFile=/etc/$SERVICE_NAME.env
WorkingDirectory=$INSTALL_DIR
ExecStart=$INSTALL_DIR/cc-switch --web
Restart=on-failure
RestartSec=3
UMask=0077
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
EOF

info "注册并启动 systemd 服务（开机自启）"
systemctl daemon-reload
systemctl enable --now "$SERVICE_NAME" >/dev/null
sleep 2
systemctl is-active --quiet "$SERVICE_NAME" || {
  journalctl -u "$SERVICE_NAME" -n 30 --no-pager || true
  fail "服务启动失败"
}

TOKEN_FILE="$SERVICE_HOME/.cc-switch/web/setup-token"
for _ in $(seq 1 30); do
  [ -f "$TOKEN_FILE" ] && break
  sleep 0.5
done

echo
echo "============================================================"
echo "  CC Switch Web 安装完成"
echo "------------------------------------------------------------"
echo "  运行用户:   $SERVICE_USER"
echo "  监听地址:   $HOST:$PORT（已开机自启: systemctl is-enabled $SERVICE_NAME）"
echo "  访问地址:   http://$SERVER_IP:$PORT"
if [ -f "$TOKEN_FILE" ]; then
  # 创建管理员账号：一次性令牌 + 随机密码（安装结束直接输出账号/密码）
  ADMIN_USER="admin"
  ADMIN_PASS="$(openssl rand -base64 12 | tr -d '=+/\n' | cut -c1-12)"
  if curl -fsS -o /dev/null -w "%{http_code}" -X POST "http://127.0.0.1:$PORT/api/auth/setup" \
      -H 'Content-Type: application/json' -H 'X-CC-Switch-Web: 1' \
      -d "{\"token\":\"$(cat "$TOKEN_FILE")\",\"username\":\"$ADMIN_USER\",\"password\":\"$ADMIN_PASS\"}" \
      | grep -q '^200$'; then
    echo "  管理员账号: $ADMIN_USER"
    echo "  初始密码:   $ADMIN_PASS"
    echo "  （请尽快登录后修改密码）"
  else
    echo "  初始化令牌: $(cat "$TOKEN_FILE")"
    echo "  打开上面的地址，用该一次性令牌创建管理员账号（用户名 admin，密码自定）"
  fi
else
  echo "  管理员账号已存在，直接登录即可（忘记密码见下方说明）"
  echo "  重置密码:   $INSTALL_DIR/cc-switch --web-reset-password"
fi
echo "============================================================"
echo
info "服务管理: systemctl status|restart|stop $SERVICE_NAME"
info "实时日志: journalctl -u $SERVICE_NAME -f"
