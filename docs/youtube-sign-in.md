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

## `castwright-engine youtube-login`

Unchanged. It still takes a "Desktop app" client and runs the loopback flow on the engine's
machine. If the stored sign-in came from the booth, `youtube-login` asks for the desktop
client again instead of reusing the limited-input one, which that flow can't use.
