#!/bin/sh
# Optional HTTP Basic auth for the dashboard/API.
#
# Enabled only when both DASHBOARD_USER and DASHBOARD_PASSWORD are set.
# Webhooks and the /healthz liveness probe are exempt in nginx.conf.
set -eu

AUTH_CONF="/etc/nginx/auth.conf"

if [ -n "${DASHBOARD_USER:-}" ] && [ -n "${DASHBOARD_PASSWORD:-}" ]; then
  (
    umask 077
    printf '%s\n' "$DASHBOARD_PASSWORD" | htpasswd -Bic /etc/nginx/.htpasswd "$DASHBOARD_USER"
  )
  chown root:nginx /etc/nginx/.htpasswd
  chmod 640 /etc/nginx/.htpasswd
  cat > "$AUTH_CONF" <<'EOF'
auth_basic "Gold Signal Bot";
auth_basic_user_file /etc/nginx/.htpasswd;
EOF
  echo "[auth] Dashboard/API Basic auth enabled for user ${DASHBOARD_USER}"
else
  : > "$AUTH_CONF"
  echo "[auth] Dashboard/API Basic auth disabled (set DASHBOARD_USER and DASHBOARD_PASSWORD to enable)"
fi
