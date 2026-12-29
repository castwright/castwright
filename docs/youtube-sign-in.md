# Signing in to YouTube

Castwright signs in to YouTube two ways. Both end up in the same place: the client ID,
client secret and refresh token are stored together in the keyring as
`castwright/youtube-oauth`. Going live, stream info, the live chat reader and the counts
all read that entry.

| How | Where it works | OAuth client type |
| --- | --- | --- |
| **Sign in** in the booth (`accounts.sign-in {platform: "youtube"}`) | any booth that can reach the engine | TVs and Limited Input devices |
| `castwright-engine youtube-login` | only on the engine's machine (it opens a loopback port) | Desktop app |

Google won't run its device flow for a "Desktop app" client, and the loopback flow needs
one. That's why the booth needs a second client. Both can live in the same Google Cloud
project.

## Create the limited-input client

Do this once, in the Google Cloud project that already has the YouTube Data API v3
enabled (the one your desktop client is in).

1. Open [Google Cloud Console → APIs & Services → Credentials](https://console.cloud.google.com/apis/credentials).
2. **Create credentials → OAuth client ID**.
3. **Application type:** *TVs and Limited Input devices*. Name it something like
   `Castwright booth sign-in`.
4. **Create**. Copy the client ID and client secret.
5. On the **OAuth consent screen**, check that the scopes include
   `https://www.googleapis.com/auth/youtube` and
   `https://www.googleapis.com/auth/youtube.readonly`. If the app is still in *Testing*,
   the Google account you'll sign in with must be on the test users list.

## Give it to the engine

Pick one.

**Keyring (recommended).** On the engine's machine:

```bash
castwright-engine youtube-device-client
```

It asks for the client ID and the secret (the secret isn't echoed). From a pipe it reads
them as two lines. It stores them as `castwright/youtube-device-client`, apart from the
sign-in itself. Like the sign-ins, it follows `CASTWRIGHT_KEYRING_SERVICE`, so a test engine
keeps its own. The engine looks it up on every sign-in, so there's no restart.

**Config.** Put the ID in the config and point at the secret the same way a stream key is
referenced:

```toml
[youtube]
device_client_id = "1234567890-abc.apps.googleusercontent.com"
device_client_secret_ref = "keyring:castwright/youtube-device-secret"  # or "env:YOUTUBE_DEVICE_SECRET"
```

The config wins over the keyring entry when both are set. Config changes need an engine
restart.

## Sign in from the booth

**Accounts → YouTube → Sign in.** The booth shows a code and `https://www.google.com/device`.
Open that on any device, enter the code and approve. The booth gets an `accounts` event when
it's done.

Over the API:

```text
POST /accounts/youtube/sign-in        (WS accounts.sign-in {"platform": "youtube"})
← {"platform": "youtube", "state": "waiting", "user_code": "WXYZ-ABCD",
   "verification_uri": "https://www.google.com/device", "expires_in": 1800,
   "message": "open https://www.google.com/device and enter WXYZ-ABCD"}

event accounts: {"platform": "youtube", "state": "signed_in", "account": "<channel title>",
                 "message": "signed in to YouTube as <channel title>"}
               (or "expired", "denied", "cancelled", "error")

POST /accounts/youtube/cancel         (WS accounts.cancel {"platform": "youtube"})
```

`status.platforms.youtube` then shows:

```json
{
  "signed_in": true,
  "account": "<channel title>",
  "channel": "UC…",
  "scopes": ["youtube", "youtube.readonly"],
  "sign_in": null
}
```

`signed_in` is `null` until the engine has looked. `sign_in` holds the waiting code while a
sign-in is open. No restart needed: off air, the next go-live and stream info use the new
sign-in. A sign-in changed while you're live waits for the next go-live — the stream keeps the
channel it went live on (see [One channel per go-live](youtube-output.md#one-channel-per-go-live)).

With no limited-input client set up, `accounts.sign-in` for YouTube answers 400 and says
what to set up. A client of the wrong type is also a 400, naming the type it needs.

## Daily quota

**YouTube gives every Google Cloud project 10,000 units a day**, and that includes the one you
made for this sign-in. Every call Castwright makes to YouTube's API spends some. The count goes
back to zero at midnight Pacific.

The video itself costs nothing: it goes out over RTMP, not the API. If the quota runs out
mid-stream, you stay live.

### Where it goes

Nearly all of it goes on live chat. YouTube closes each chat connection after about 10 seconds,
and every reopen costs 5 units, however quiet the chat is.

| What | Units |
| --- | --- |
| An hour live, with chat and counts | 1,397 and 1,580 on two test streams (2026-12-28) |
| Going live | 41 on a test stream (2026-12-28), by the engine's own count |
| Opening or closing a poll | 20 each |
| Changing the video's category, or writing chapters | about 50 |
| Starting a recording upload | none — uploads have their own limit of 100 a day |

**A fresh day covers roughly 5.5 hours of full-speed chat.** That's an estimate from the busier
of those two streams, not a measured limit. Two streams on the same Pacific day share the
10,000.

The engine keeps its own count, using Google's
[cost table](https://developers.google.com/youtube/v3/determine_quota_cost) as of 2026-12-28.
The booth shows it as [**API quota today**](booth.md#accounts). Google's own number is on the
**Quotas** page in the Google Cloud console. We haven't compared the two over a full day yet.
If anything else uses the same Google Cloud project, the engine can't see what it spends.

Engines up to 0.1.142 count live-broadcast calls at 50 units instead of 1, a poll's at 50 instead of
20, and 100 for an upload, so their number runs higher than Google's.

### What happens as it runs down

- **All day:** the engine spreads what's left over a 6-hour stream, or the
  [`planned_hours`](#making-it-last) you set. As the quota drops, it
  waits longer between chat reads, up to a minute.
- **At 70 %:** the booth's gauge marks the warning, and the log says so.
- **At 90 %:** the engine stops reading YouTube. Super Chats, memberships and the viewer and
  subscriber counts stop. The last 10 % is kept for going live
  and ending the broadcast. Reading picks up again after midnight Pacific.

**Chat on screen carries on if you run
[Chatwright](https://github.com/castwright/chatwright#with-castwright).** When the engine's chat feed pauses, Chatwright goes back to reading
YouTube's chat page, which costs no quota. We watched it happen on a public stream on 2026-12-28,
with `daily_quota` set low to reach the 90 % mark early: the next YouTube messages still showed up,
once each. We haven't run out a real 10,000-unit day.

**Streaming Unlisted? Use Chatwright 2.3.1 or later.** On 2.3.0, if no source reads the broadcast
you're on — it's Unlisted, or on a channel that isn't in Chatwright's list — YouTube chat stops at
90 %, and chat from another channel in the list can show up instead
([chatwright#249](https://github.com/castwright/chatwright/issues/249)). 2.3.1 reads the engine's own
broadcast there. We tested it on a live Unlisted stream on 2026-12-29: chat carried on past the cut,
each message once, and no other channel's chat showed.

Twitch isn't affected by any of this.

### Making it last

**Streaming longer than 6 hours? Say so in the config.** The engine then paces chat to last the
whole stream, instead of running at full speed and stopping partway:

```toml
[youtube]
planned_hours = 12   # 1 to 24; 6 if you leave it out
```

At 12 hours a fresh day works out to a chat read about every 24 seconds, so YouTube messages can
show up that late. It takes an engine restart, and engine 0.1.143 or newer.

For a fixed floor instead, set `CASTWRIGHT_YOUTUBE_EVENTS_MIN_GAP_S` in the engine's environment:
the shortest time between chat reads. At `30`, chat costs about 600 units an hour instead of about 1,500.
The price is that YouTube messages can show up to half a minute late. It takes an engine restart.

### Getting more from Google

**If Google gives your project a bigger quota, tell the engine.** It can't look the number up, so
until you do it slows down and stops as if you had 10,000:

```toml
[youtube]
daily_quota = 50000   # units a day; 10000 if you leave it out
```

The 70 % and 90 % marks move with it. Setting it higher than Google gave you doesn't get you more:
YouTube starts refusing calls mid-stream, and there may be nothing left for ending the broadcast.
It takes an engine restart, and engine 0.1.143 or newer.

The way to ask for more is Google's
[Audit and Quota Extension Form](https://support.google.com/youtube/contact/yt_api_form). It
starts a compliance audit of your project, and you have to pass that before you get more.

- Expect to supply your project number, a privacy policy, terms of use, screenshots, and
  diagrams of how the app is built and used. The upload use case also wants a recording of an
  upload.
- Google doesn't say how long it takes, or promise a yes. We haven't been through it, and don't
  know how it treats one person running their own copy of Castwright.
- Google's quota pages don't mention a way to pay for more.

**Don't make extra projects to get around the limit.** YouTube's
[developer policies](https://developers.google.com/youtube/terms/developer-policies) (section
III.D) allow one project per API client.

## `castwright-engine youtube-login`

Unchanged. It still takes a "Desktop app" client and runs the loopback flow on the engine's
machine. If the stored sign-in came from the booth, `youtube-login` asks for the desktop
client again instead of reusing the limited-input one, which that flow can't use.
