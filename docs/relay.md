# Ko-fi, Buy Me a Coffee and Patreon through castwright-relay

Ko-fi, Buy Me a Coffee and Patreon only talk webhooks: they post each tip or pledge to a public URL. The engine
never listens on the internet, so a small relay sits in between. The site posts to the relay,
the relay holds the tip on disk, and the engine connects out to the relay and picks it up.

**Tips are recorded only while you're live, but none are lost to being off air.** The engine
doesn't ack a tip it can't record yet; it asks again every 30 seconds, and the relay keeps it on
disk for up to 24 hours. So a tip from overnight lands on the hit list when the show starts, if
that's within a day. Older than that, the relay drops it.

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

### Buy Me a Coffee (#244)

| BMAC event | Stream event |
| --- | --- |
| `donation.created` | `kind: donation`, the amount and currency, the supporter's note as the message |
| `membership.started` | `kind: member`, with the membership level's name (a US dollar membership also counts toward the dollar total) |
| `donation.refunded` | `kind: donation` with `refund: true` and the message "Refunded" |
| `membership.cancelled` | `kind: member` with `refund: true` and the message "Membership cancelled" |

- **Refunds and cancellations** are notes on the hit list. They're never counted, alerted,
  credited or shown in a ticker, and the original tip or membership stays in the totals.
- **Private supporters** show as "Anonymous" with no message. That covers a hidden note
  (`note_hidden`), and a name BMAC marks as anything but the supporter's own
  (`supporter_name_type` other than `default`). The relay drops the name and note before it
  writes anything to disk.
- **Dropped at the relay:** the e-mail address, the supporter id, the Stripe ids and the fees.
- **Other event types** (extras, commissions, wishlist, `membership.updated`, monthly
  support) are answered `200` and dropped. A failure would count toward BMAC switching the
  webhook off.
- **Dashboard tests:** BMAC's **Send test** button sends `live_mode: false`. It reaches the hit
  list as a test event: shown, never counted.

### Patreon (#434)

A new patron pops up like a sub: alert box, hit list, and the credits under their tier (see
[Every patron in the credits](#every-patron-in-the-credits)).

| Patreon trigger | Stream event |
| --- | --- |
| `members:pledge:create` | `kind: member`, the tier's title, and the pledge in the dollar total when the campaign is in US dollars |
| `members:create` with `patron_status: active_patron` | the same event: one new patron is one alert |
| `members:pledge:delete` | `kind: member` with `refund: true` and the message "Pledge cancelled" |

- **One patron, one alert:** Patreon can fire `members:create` and `members:pledge:create`
  for the same new patron, and it retries. The relay files both create triggers under
  `create:<member id>` and takes it once; a cancellation is `delete:<member id>`.
- **Off air:** a pledge made while you're off air (a 3 a.m. patron) waits like a tip and lands
  on the hit list when the show starts. It counts in the totals and the credits, but it never
  pops on the alert box: only a pledge that comes in while you're live does. A tip held from
  off air still alerts at go-live, as before. One gap: if the relay socket happens to be down
  when you go live and reconnects after, a held pledge arrives on air and alerts.
- **Cancellations** are notes on the hit list, like BMAC's: never counted, alerted, credited or
  shown in a ticker.
- **Not shown:** tier changes (`members:pledge:update`, `members:update`), `members:delete`,
  free followers and post triggers. They're answered `200` and dropped.
- **Dropped at the relay:** the e-mail address, the creator's note on the patron, the
  address, the user and campaign ids and the charge history. What's kept is the patron's
  name, the tier's title, the pledge in cents and the campaign's currency.
- **Currency:** Patreon puts it on the campaign, not the member. If the webhook's `included`
  doesn't carry the campaign, the pledge still shows with its tier but doesn't count toward
  the dollar total.

### Every patron in the credits

The webhook only hears about pledges that start or end. To thank everyone who's already a
patron, the engine reads the campaign's members straight from Patreon's API — no relay in
between — and the credits roll them first, one heading per tier. Needs engine 0.1.97 or later.

Get a token from your client on Patreon's
[client page](https://www.patreon.com/portal/registration/register-clients), then store it:

```bash
castwright-engine patreon-login
```

It asks for the **Creator's Access Token**. The **Refresh Token**, **Client ID** and **Client
Secret** are optional, but come as a set: with all three, a token Patreon refuses is refreshed
and the new pair stored. Nothing typed is shown. It's kept in the keyring as
`<service>/patreon`, and a running engine picks it up within a minute.

- **When it reads:** once at start, then every 30 minutes. Change that with
  `[patreon] every_minutes = 60` (5 to 1440).
- **Who's in:** active patrons only. A patron who hid their name is left out.
- **The order:** the dearest tier first, each under "Patreon — <tier title>"; patrons with no
  tier come last under "Patrons". Names are alphabetical within a tier.
- **A pledge made on stream** goes under its tier too, not under subs and members. Ko-fi and
  Buy Me a Coffee memberships still go under subs.
- **Before and after the stream:** patrons roll before the first stream too, and after a
  stream ends.
- **Kept in memory only:** names and tier titles. A failed read keeps the last list. Nothing
  goes to disk, and no token or name is ever logged.
- **The overlay:** the credits overlay's `kinds` option gains `patrons`, first in the default
  `patrons,gifts,subs,cheers,super_chats,tips,raids`.
- `CASTWRIGHT_PLATFORMS=off` leaves the token unread.

`status.platforms.patreon` says how it's doing: `state` (`no-token`, `ok`, `refused`,
`error`, or `off`), `patrons` and `tiers` counts, `fetched_at_ms` (the last good read),
`fetches`, `errors`, and a `message` when something's wrong.

## The treat menu (#442)

Viewers can send Aaron food by buying a delivery-app e-gift card and mailing it to the treats
inbox. The relay serves the public page that says what's on the menu, which app's card
to buy and where to send it. **No payment goes through the relay or this page.**

The menu and the page need engine 0.1.72 or later and booth 0.1.7 or later. Reading the
inbox (#470) and the order queue (booth#93) aren't built yet, so for now a gift card that
arrives is handled by hand. None of it has run on the real relay yet.

- `GET /treats` is the page. `GET /treats/img/{id}` serves an item's picture.
- The menu comes only from the engine, over its socket, which gets it from the booth's Treats
  panel ([Booth](booth.md#treats)) through `POST /treats/menu` or `treats.menu.set` (admin only; the engine
  keeps it in `treats-menu.json` beside its tokens). The engine sends it on every new socket and
  after every change: `{"type":"menu","menu":{…}}`. The relay answers `{"type":"menu_saved"}`
  or `{"type":"menu_refused","why":…}`, and keeps it in `menu.json` next to the queue.
- A menu has a title, the inbox address, a gift card link per app (DoorDash, Uber Eats or
  Grubhub, `https` only), and up to 60 items: app, restaurant, name, a rough price with
  delivery, and an optional PNG, JPEG or WebP picture up to 512 KiB.
- The page says up front that a treat that can't be ordered stays as credit and counts as a
  tip. It never shows the delivery address, the account or a balance; the menu has no field
  for them.
- The page is locked down: a strict Content Security Policy (no scripts, no forms, no outside
  pictures), `noindex`, and no referrer.
- No menu yet, or an empty one, shows "No treats on the menu right now."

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
| `CASTWRIGHT_RELAY_BMAC_SECRET_FILE` | path to Buy Me a Coffee's webhook signing secret, mounted from the same Secret. Without it, `/hooks/bmac` returns 404. BMAC shows it on the webhook's page under **Integrations → Webhooks**. |
| `CASTWRIGHT_RELAY_PATREON_SECRET_FILE` | path to Patreon's webhook secret, mounted from the same Secret. Without it, `/hooks/patreon` returns 404. Patreon shows it on the webhook in the [developer portal](https://www.patreon.com/portal/registration/register-webhooks). |
| `CASTWRIGHT_RELAY_LISTEN` | `0.0.0.0:8790` (the image's default) |
| `CASTWRIGHT_RELAY_DATA` | `/data` (the image's default). Mount a small volume there so held tips survive a restart. Without one, a restart loses tips the engine hasn't picked up yet. |

- **Secrets:** the tokens and the BMAC and Patreon secrets live only in the Kubernetes Secret, never in the image or a manifest.
  - Mount them as files and use the `_FILE` variables.
  - `CASTWRIGHT_RELAY_ENGINE_TOKEN`, `CASTWRIGHT_RELAY_KOFI_TOKEN`, `CASTWRIGHT_RELAY_BMAC_SECRET` and `CASTWRIGHT_RELAY_PATREON_SECRET` also work as plain environment variables, filled from the Secret.
  - The relay never logs any of them.
- **Replicas:** one. The queue is a file on that volume, not shared between pods, so use a `Recreate` rollout rather than a rolling one.
- **Health:** `GET /healthz` answers `ok`, for liveness and readiness probes.

### One public hostname

Both kinds of traffic come in through one public hostname, `relay.example.com` below. A
Cloudflare Tunnel route points it at the relay's Service on port 8790.

- `POST https://relay.example.com/hooks/kofi`: Ko-fi's webhooks. Put this URL in Ko-fi's
  webhook settings.
- `POST https://relay.example.com/hooks/bmac`: Buy Me a Coffee's webhooks. Add a webhook with
  this URL under **Integrations → Webhooks** and pick at least `donation.created`,
  `donation.refunded`, `membership.started` and `membership.cancelled`.
- `POST https://relay.example.com/hooks/patreon`: Patreon's webhooks. Add a webhook with
  this URL in Patreon's developer portal and pick `members:create`, `members:pledge:create`
  and `members:pledge:delete`.
- `GET https://relay.example.com/treats`: the public treat menu. Link it from the stream.
- `wss://relay.example.com/engine`: the engine's WebSocket. The engine connects out to it and
  authenticates with `Authorization: Bearer <engine token>`.

Cloudflare carries WebSockets through a tunnel without extra settings. Cloudflare closes a
connection that has been idle for about 100 s, so the relay pings the engine every 30 s to
keep it open.

If Cloudflare Access protects the hostname, exempt `/hooks/kofi`, `/hooks/bmac`,
`/hooks/patreon`, `/treats` and `/engine`. Viewers, Ko-fi, BMAC and Patreon can't sign in, and the engine authenticates with its own token. The relay refuses anything without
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

BMAC's **Send test** button is safe on the live relay: its events carry `live_mode: false`
and land on the hit list as test events, which never count.

## How delivery works

- The relay answers `200` once the tip is on disk. A wrong Ko-fi verification token, or a
  missing or wrong BMAC signature (`x-signature-sha256`, the HMAC-SHA256 of the raw body),
  gets `401`, and the relay's log says only `kofi: refused` or `bmac: refused`. Patreon's
  `X-Patreon-Signature` is the hex HMAC-MD5 of the raw body; a missing or wrong one gets `401`
  and `patreon: refused`.
- All three sites retry a post they didn't hear back about. The relay takes each
  `kofi_transaction_id` once, and each BMAC event type and payment or membership id once.
  BMAC's `event_id` changes from one delivery attempt to the next, so it can't de-dup.
  Patreon's are de-duped by member id and create or delete.
  The engine de-dups by the same ids.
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
| `repeats` | tips the relay sent again after a reconnect that were already on the hit list: acked, never shown or alerted twice |
| `later` | tips that came in off air, waiting for the show |
| `dropped` | tips that could never be recorded |
| `restarts`, `retry_in_ms` | new sockets after a drop, and when the next try is |
| `menu`, `menu_error` | the treat menu at the relay: `sent`, `saved` or `refused` (with why); left out with no menu |

A dropped socket is replaced after a backoff (1 s, doubling to a minute). Nothing is lost
while it's down; the relay holds the tips.
