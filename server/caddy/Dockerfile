# Caddy with the DuckDNS DNS plugin, so the Let's Encrypt certificate is obtained through the
# DuckDNS API (DNS-01) and only port 443 has to be forwarded on the router.
FROM caddy:2.10-builder AS builder
RUN xcaddy build --with github.com/caddy-dns/duckdns

FROM caddy:2.10
COPY --from=builder /usr/bin/caddy /usr/bin/caddy
