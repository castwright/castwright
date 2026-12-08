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

## The image

CI publishes the relay as a container image for `linux/amd64` and `linux/arm64`:

```
ghcr.io/castwright/castwright-relay
```

- **From `main`:** the tags `main` and `sha-<short sha>`.
- **From each Castwright release:** the tags `<version>`, `<major>.<minor>` and `latest`.

Each run's summary names the multi-arch digest. Pin the deployment to that digest.

The image holds the binary and nothing else: no tokens and no config. It runs as a non-root
user, listens on `0.0.0.0:8790`, and keeps its queue in `/data`.

To build it yourself, from the repo root:

```bash
docker buildx build -f crates/castwright-relay/Dockerfile --platform linux/amd64,linux/arm64 .
```

## Deploying it

The relay runs on the home Kubernetes cluster (Raspberry Pi, so arm64). It's deployed with Flux
from the private cluster-management repo. This repo holds no manifests; the Deployment, Service,
Secret and tunnel route all live there. What that deployment needs to give the relay:

| Setting | Value |
| --- | --- |
| `CASTWRIGHT_RELAY_ENGINE_TOKEN_FILE` | path to the engine token, mounted from a Secret. Required, 24+ characters. Make one with `openssl rand -hex 32`. |
| `CASTWRIGHT_RELAY_KOFI_TOKEN_FILE` | path to Ko-fi's verification token, mounted from the same Secret. Without it, `/hooks/kofi` returns 404. Ko-fi shows the token under **Settings → More → API → Webhooks → Advanced → Verification Token**. |
| `CASTWRIGHT_RELAY_LISTEN` | `0.0.0.0:8790` (the image's default) |
| `CASTWRIGHT_RELAY_DATA` | `/data` (the image's default). Mount a small volume there so held tips survive a restart. Without one, a restart loses tips the engine hasn't picked up yet. |

- **Secrets:** both tokens live only in the Kubernetes Secret, never in the image or a manifest.
  - Mount them as files and use the `_FILE` variables.
  - `CASTWRIGHT_RELAY_ENGINE_TOKEN` and `CASTWRIGHT_RELAY_KOFI_TOKEN` also work as plain environment variables, filled from the Secret.
  - The relay never logs either token.
- **Replicas:** one. The queue is a file on that volume, not shared between pods, so use a `Recreate` rollout rather than a rolling one.
- **Health:** `GET /healthz` answers `ok`, for liveness and readiness probes.

### One public hostname

Both kinds of traffic come in through one public hostname, `relay.example.com` below. A
Cloudflare Tunnel route points it at the relay's Service on port 8790.

- `POST https://relay.example.com/hooks/kofi`: Ko-fi's webhooks. Put this URL in Ko-fi's
  webhook settings.
- `wss://relay.example.com/engine`: the engine's WebSocket. The engine connects out to it and
  authenticates with `Authorization: Bearer <engine token>`.

Cloudflare carries WebSockets through a tunnel without extra settings. Cloudflare closes a
connection that has been idle for about 100 s, so the relay pings the engine every 30 s to
keep it open.

If Cloudflare Access protects the hostname, exempt `/hooks/kofi` and `/engine`. Ko-fi can't
sign in, and the engine authenticates with its own token. The relay refuses anything without
the right token.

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
relay (a second deployment with its own hostname and tokens), never at the live one: a test from Ko-fi looks like a real tip and counts toward the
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
