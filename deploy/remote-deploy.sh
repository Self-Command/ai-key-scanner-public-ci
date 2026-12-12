#!/usr/bin/env bash
set -euo pipefail

old_dir="/opt/ai-key-scanner"
compose_file="/root/ai-key-scanner-compose.yml"
preserved_env="/root/ai-key-scanner.env.preserve"

if [[ -f "$old_dir/.env" ]]; then
  cp "$old_dir/.env" "$preserved_env"
fi
if [[ -f "$old_dir/docker-compose.yml" ]]; then
  docker compose -f "$old_dir/docker-compose.yml" down \
    --remove-orphans || true
fi

# Rebuild the deployment files, but never the database volume.  A normal
# redeploy must preserve scan history, findings and the admin marker.
rm -rf "$old_dir"
mkdir -p "$old_dir"
cp "$compose_file" "$old_dir/docker-compose.yml"
mkdir -p "$old_dir/nginx"
if [[ -f /root/key.spacedo.org.conf ]]; then
  cp /root/key.spacedo.org.conf "$old_dir/nginx/key.spacedo.org.conf"
fi

if [[ -f "$preserved_env" ]]; then
  grep -vE '^(PORT=|WEB_PORT=|API_PROXY_URL=|IMAGE_TAG=|PANEL_KINGFISHER_BIN=|KINGFISHER_VERSION=)' \
    "$preserved_env" > "$old_dir/.env" || true
else
  : > "$old_dir/.env"
fi

if ! grep -q '^DATABASE_URL=.\+' "$old_dir/.env"; then
  db_pass="$(openssl rand -hex 24)"
  cat >> "$old_dir/.env" <<EOF
POSTGRES_DB=panel
POSTGRES_USER=panel
POSTGRES_PASSWORD=${db_pass}
DATABASE_URL=postgres://panel:${db_pass}@postgres:5432/panel
EOF
fi

cat >> "$old_dir/.env" <<EOF
PORT=18000
WEB_PORT=13000
API_PROXY_URL=http://api:8000
IMAGE_TAG=latest
PANEL_KINGFISHER_BIN=/opt/kingfisher/kingfisher
EOF

if ! grep -q '^PANEL_SECRET_KEY=.\+' "$old_dir/.env"; then
  printf 'PANEL_SECRET_KEY=%s\n' "$(openssl rand -hex 32)" >> "$old_dir/.env"
fi
if ! grep -q '^PANEL_ADMIN_PASSWORD=.\+' "$old_dir/.env"; then
  echo "PANEL_ADMIN_PASSWORD is missing; refusing to create an admin with a known credential" >&2
  exit 1
fi

if [[ -n "${IMAGE_ARCHIVE:-}" && -f "$IMAGE_ARCHIVE" ]]; then
  docker load -i "$IMAGE_ARCHIVE"
else
  echo "IMAGE_ARCHIVE is missing; refusing to start without freshly built images" >&2
  exit 1
fi

cd "$old_dir"
docker compose up -d --remove-orphans --no-build

for _ in $(seq 1 60); do
  if curl -fsS --max-time 3 http://127.0.0.1:18000/api/health >/dev/null \
    && curl -fsS --max-time 3 http://127.0.0.1:13000/login >/dev/null; then
    nginx -t
    systemctl reload nginx
    docker compose ps
    exit 0
  fi
  sleep 3
done

docker compose ps
docker compose logs --tail 80 api web migrate postgres >&2
exit 1
