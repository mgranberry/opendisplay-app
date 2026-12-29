# syntax=docker/dockerfile:1.7
# Hardened non-root (UID 1000) multi-stage container serving OpenDisplay Studio Web.
# Build from the repository root after compiling both the FRB WASM bridge and Flutter Web:
#   cd app && flutter pub get && flutter_rust_bridge_codegen build-web --release && flutter build web --release --no-pub
#   docker build -f infra/deploy/Dockerfile -t opendisplay-studio-web .
# Note: `flutter build web` alone omits `pkg/od_bridge_bg.wasm` and is only for local
# Dart-only UI smoke checks; production containers require the compiled FRB WASM bundle.

FROM alpine:3.21 AS web-assets
ARG WEB_BUILD_DIR=app/build/web
WORKDIR /stage
COPY ${WEB_BUILD_DIR}/ /stage/web/
RUN test -f /stage/web/index.html \
    && test -f /stage/web/pkg/od_bridge_bg.wasm \
    && find /stage/web -type d -exec chmod 0755 {} + \
    && find /stage/web -type f -exec chmod 0644 {} +

FROM nginx:1.27-alpine AS runtime

RUN addgroup -g 1000 -S opendisplay \
    && adduser -u 1000 -S -G opendisplay -H -s /sbin/nologin opendisplay \
    && rm -rf /usr/share/nginx/html/* /etc/nginx/conf.d/* \
    && mkdir -p /usr/share/nginx/html /tmp/nginx \
    && chown -R 1000:1000 /usr/share/nginx/html /tmp/nginx

COPY --chown=1000:1000 infra/deploy/nginx.conf /etc/nginx/nginx.conf
COPY --from=web-assets --chown=1000:1000 /stage/web/ /usr/share/nginx/html/

EXPOSE 8080

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD wget -q -O /dev/null http://127.0.0.1:8080/health || exit 1

USER 1000:1000
CMD ["nginx", "-g", "daemon off;"]
