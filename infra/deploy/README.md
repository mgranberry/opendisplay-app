# OpenDisplay Studio Web Deployment (`OD-202`)

Hardened, `amsorta`-style Docker Compose deployment for OpenDisplay Studio Web (`opendisplay-web` + outbound-only `cloudflared` tunnel sidecar).

## Security & Runtime Profile

- **Non-root `UID 1000:1000`** (`opendisplay` user inside `nginx:1.27-alpine`).
- **Read-only root filesystem** (`read_only: true`, `tmpfs: /tmp:noexec,nosuid,size=16m`), `cap_drop: [ALL]`, `security_opt: [no-new-privileges:true]`, `init: true`.
- **Zero public inbound ports**: `opendisplay-web` binds loopback `127.0.0.1:8080` by default; `cloudflared` connects outbound to Cloudflare and forwards to `http://opendisplay-web:8080` over the internal Docker network.
- **HTTPS Secure Context for Web Bluetooth**: terminating TLS at Cloudflare's edge satisfies Chromium's mandatory `window.isSecureContext` requirement for `navigator.bluetooth`.
- **Token isolation**: `TUNNEL_TOKEN` lives strictly in `cloudflared.env` and is never exposed to the `opendisplay-web` container.
- **Caching & MIME policy (`nginx.conf`)**:
  - `application/wasm` for `.wasm` modules.
  - `Cache-Control: no-store` on `/health`.
  - `Cache-Control: no-cache, must-revalidate` on `index.html`, `flutter_bootstrap.js`, `flutter_service_worker.js`, `version.json`, and `manifest.json` so deployments roll out immediately without stale ServiceWorker traps.
  - `Cache-Control: public, max-age=31536000, immutable` on `/canvaskit/`, `/assets/`, `/icons/`, `/pkg/`, and `.wasm`/media assets.

## Quick Start

1. Build the Flutter Web bundle:

```sh
cd app && flutter build web --release
```

2. Build and start locally (available at `http://127.0.0.1:8080`, which is a secure context for Web Bluetooth):

```sh
cd infra/deploy
docker compose up -d --build
curl -fsS http://127.0.0.1:8080/health
```

3. Enable the outbound Cloudflare Tunnel (configure the tunnel's public hostname to point to `http://opendisplay-web:8080`):

```sh
cp cloudflared.env.example cloudflared.env
# Edit cloudflared.env and set TUNNEL_TOKEN=...
docker compose --profile tunnel up -d
```
