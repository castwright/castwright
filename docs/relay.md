# Ko-fi tips through castwright-relay

Ko-fi only talks webhooks: it posts each tip to a public URL. The engine never listens on the
internet, so a small relay sits in between. Ko-fi posts to the relay, the relay holds the tip
on disk, and the engine connects out to the relay and picks it up. Buy Me a Coffee will use the
same relay (#244).

Tips become stream events like StreamElements tips do: `platform: external`, with the name,
amount, currency and message. The message stays off air unless an overlay opts in, like every
other viewer message.

| Ko-fi `type` | Stream event |
| --- | --- |
| `Donation`, `Commission`, `Shop Order` | `kind: donation`, the amount and currency |
| `Subscription` | `kind: member`, with the tier name (a US dollar payment also counts toward the dollar total) |

A private tip (`is_public: false`) shows as "Anonymous" with no message. The relay drops the
name and message before it writes anything to disk. The relay also never keeps the e-mail
address, the shipping address or the shop items.

## What the relay needs

- A small always-on host with a public name and HTTPS: a $5 VPS, or the home relay box behind
  a tunnel. One core and 64 MB of memory are plenty.
- A reverse proxy for TLS (Caddy below). The relay itself speaks plain HTTP on localhost.

## Run it

1. Build it on the host, or build it elsewhere and copy the binary over:

   ```bash
   cargo build --release -p castwright-relay
   ```

2. Make two secrets. The engine token is yours. The Ko-fi token is on Ko-fi under
   **Settings → More → API → Webhooks → Advanced → Verification Token**.

   ```bash
   sudo install -d -m 700 /etc/castwright-relay
   openssl rand -hex 32 | sudo tee /etc/castwright-relay/engine-token >/dev/null
   sudo tee /etc/castwright-relay/kofi-token >/dev/null   # paste it, then Ctrl-D
   sudo chmod 600 /etc/castwright-relay/*
   ```

3. Run it as a service. `/etc/systemd/system/castwright-relay.service`:

   ```ini
   [Unit]
   Description=castwright-relay
   After=network-online.target

   [Service]
   ExecStart=/usr/local/bin/castwright-relay
   DynamicUser=yes
   StateDirectory=castwright-relay
   LoadCredential=engine-token:/etc/castwright-relay/engine-token
   LoadCredential=kofi-token:/etc/castwright-relay/kofi-token
   Environment=CASTWRIGHT_RELAY_ENGINE_TOKEN_FILE=%d/engine-token
   Environment=CASTWRIGHT_RELAY_KOFI_TOKEN_FILE=%d/kofi-token
   Restart=on-failure

   [Install]
   WantedBy=multi-user.target
   ```

   ```bash
   sudo systemctl enable --now castwright-relay
   ```

4. Put TLS in front. A `Caddyfile`:

   ```
   relay.example.com {
       reverse_proxy 127.0.0.1:8790
   }
   ```

5. In Ko-fi's webhook settings, set the URL to `https://relay.example.com/hooks/kofi`.

### Settings

All from the environment, so no token sits on a command line:

| Variable | |
| --- | --- |
| `CASTWRIGHT_RELAY_LISTEN` | where to listen, default `127.0.0.1:8790` |
| `CASTWRIGHT_RELAY_DATA` | the queue's folder, default `$STATE_DIRECTORY` (systemd) or `./relay-data` |
| `CASTWRIGHT_RELAY_ENGINE_TOKEN` | the engine's token: required, 24 characters or more |
| `CASTWRIGHT_RELAY_KOFI_TOKEN` | Ko-fi's verification token. Without it, `/hooks/kofi` is a 404 |

Each token can come from a file instead: add `_FILE` to the name and give the path.

## Point the engine at it

In the engine config:

```toml
[relay]
url = "wss://relay.example.com/engine"
```

Then store the engine token on the engine's machine. It isn't shown.

```bash
castwright-engine relay-login
```

It's kept in the keyring as `castwright/relay`, and a running engine picks it up within a
minute. `CASTWRIGHT_KEYRING_SERVICE` moves it like every other sign-in, and
`CASTWRIGHT_PLATFORMS=off` leaves the relay out. The URL must be `wss://`; plain `ws://` is
taken only for localhost.

## Try it without a real tip

Ko-fi's **Send Single Donation Test** button posts a made-up donation. Point it at a staging
relay, never at the live one: a test from Ko-fi looks like a real tip and counts toward the
totals.

## How delivery works

- The relay answers Ko-fi `200` once the tip is on disk. A wrong verification token gets
  `401`, and the relay's log says only `kofi: refused`.
- Ko-fi retries a post it didn't hear back about. The relay takes each `kofi_transaction_id`
  once, and the engine de-dups by it too.
- The engine acks each tip once it's on the hit list. The relay holds a tip until then, for up
  to 24 hours, through restarts of either side.
- A tip that arrives while the engine is off air isn't acked. The engine tries it again every
  30 seconds, so it lands on the hit list once the show starts, if that's within 24 hours.
- One engine at a time. A second engine with the same token takes over the socket.

## Status

`status.platforms.relay` says how the socket is doing:

| Field | Meaning |
| --- | --- |
| `state` | `waiting` (no token, or the relay refused it), `connecting`, `live`, `offline` (dropped, retrying), or `off` |
| `signed_in` | an engine token is stored |
| `message` | why it's waiting, offline or off |
| `events` | tips recorded since the engine started |
| `later` | tips that came in off air, waiting for the show |
| `dropped` | tips that could never be recorded |
| `restarts`, `retry_in_ms` | new sockets after a drop, and when the next try is |

A dropped socket is replaced after a backoff (1 s, doubling to a minute). Nothing is lost
while it's down; the relay holds the tips.
