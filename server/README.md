# Home Assistant + Mosquitto server

Docker setup for the Home Assistant instance and the MQTT broker that the pool controller uses.

Only configuration is kept in git. Everything the containers write lives in `$POOL_SERVER_DIR`,
outside the repository. That covers the Home Assistant database, users and auth tokens, `secrets.yaml`,
the Nabu Casa keys, the Mosquitto password file and the logs.

| In git (`server/`) | In `$POOL_SERVER_DIR` (default `~/pool-server`) |
|---|---|
| `docker-compose.yaml` | `homeassistant/`: the whole HA config directory |
| `mosquitto/mosquitto.conf`, mounted read-only | `mosquitto/passwd`: MQTT users (hashed) |
| `homeassistant/configuration.yaml`, the starting point (copied once) | `mosquitto/data/`, `mosquitto/log/` |
| `.env.example` | (`server/.env` points here; git-ignored) |
| `setup.sh` | |

## First-time setup

```bash
cd server
./setup.sh            # first run creates .env from .env.example and stops; check it
./setup.sh            # creates the data dir, asks for the MQTT passwords, starts the stack
```

`setup.sh` creates two MQTT users:
- `homeassistant`: enter it in HA under **Settings → Devices & services → MQTT**, with broker `localhost`, port 1883.
- `pool-controller`: the ESP32 firmware uses it (entered on its setup page) and so do the scripts (`MQTT_USER` / `MQTT_PW` in `.scripts/secret_environment.sh`; see `scripts/README.md`).

The script never overwrites existing files, and it needs only Docker, not sudo. The ownership fixes and
password hashing run inside the `eclipse-mosquitto` image.

## Everyday commands

```bash
cd server
docker compose ps
docker compose logs -f mosquitto
docker compose pull && docker compose up -d     # update images
docker compose restart mosquitto                # after editing mosquitto/mosquitto.conf
```

Add or change an MQTT user (the data dir is mounted as `/m`):

```bash
. ./.env && docker run --rm -it -v "$POOL_SERVER_DIR/mosquitto:/m" eclipse-mosquitto:2 \
  sh -c 'mosquitto_passwd /m/passwd <user> && chown 1883:1883 /m/passwd && chmod 0700 /m/passwd'
docker compose restart mosquitto
```

## Config changes

- **Mosquitto:** edit `server/mosquitto/mosquitto.conf` in git, then restart the container.
- **Home Assistant:** `configuration.yaml` is copied into `$POOL_SERVER_DIR` only on the first run. After that,
  HA's copy is the live one. If you change it there and want the change tracked, copy it back into
  `server/homeassistant/`. Don't commit `secrets.yaml` or anything under `.storage/`.

## Remote access: DuckDNS

The optional `duckdns` service keeps `<subdomain>.duckdns.org` pointing at your public IP.
Set it up once:

1. Sign in at https://www.duckdns.org, add a subdomain, and copy the token.
2. In `server/.env`, set `COMPOSE_PROFILES=remote`, `DUCKDNS_SUBDOMAIN=<subdomain>` and
   `DUCKDNS_TOKEN=<token>`.
3. Run `docker compose up -d`, then `docker compose logs duckdns`. It should say `Your IP was updated`.
4. Check with `dig +short <subdomain>.duckdns.org`. It must match `curl -4 ifconfig.me`.

## Remote access: HTTPS with Caddy

With the `remote` profile, `caddy` serves `https://<subdomain>.duckdns.org` and proxies it to HA.
It runs on the host network and talks to HA at 127.0.0.1:8123. It gets the Let's Encrypt
certificate through DuckDNS (DNS-01), so the router only needs **TCP 443** forwarded to this
machine. Don't forward 8123 or 1883.

The image is built locally (`caddy/Dockerfile` adds the DuckDNS plugin). The certificate and ACME
account are kept in `$POOL_SERVER_DIR/caddy/`.

Home Assistant has to trust the proxy, or it answers "400: Bad Request". Since HA 2026.x this is set
in the UI, not in `configuration.yaml`: go to **Settings → System → Network → HTTP server**, turn
on *Use X-Forwarded-For*, and add trusted proxies `127.0.0.1` and `::1`. HA restarts; confirm the
change within 5 minutes or it reverts.

Then set **Settings → System → Network → Home Assistant URL** to `https://<subdomain>.duckdns.org`
for the Internet address and `http://<server-ip>:8123` for the local network. Also turn on
multi-factor authentication for every user.

```bash
docker compose build --pull caddy && docker compose up -d caddy   # update Caddy
docker compose logs caddy | grep -i certificate
```

## Backup

Back up `$POOL_SERVER_DIR`. The whole state is in that directory and in this repo.
