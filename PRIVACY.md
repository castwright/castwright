# Privacy

Castwright is a streaming app that runs on your own computer. There's no Castwright account, no analytics and no telemetry.

## What it signs in to

When you sign in to Twitch, YouTube, StreamElements or Streamlabs, Castwright stores the sign-in token in your operating system's keyring on that machine. It uses the token only to talk to that platform's own API, for things like starting a broadcast, reading chat and showing alerts on your stream.

## YouTube and Google

Castwright asks Google for access to your YouTube account (the `youtube` scope) so it can create and run broadcasts, read live chat and post to it. That data goes straight between your computer and Google. Castwright doesn't send it anywhere else, sell it, or use it for ads.

Castwright's use of information received from Google APIs follows the [Google API Services User Data Policy](https://developers.google.com/terms/api-services-user-data-policy), including the Limited Use requirements.

To revoke access, remove Castwright at [myaccount.google.com/permissions](https://myaccount.google.com/permissions), or delete the sign-in from your keyring.

## The event relay

If you run `castwright-relay`, it receives Ko-fi, Buy Me a Coffee and Patreon webhooks and queues them until your engine picks them up. It runs on a server you control and gets nothing from Google.

## Questions

Open an issue on [castwright/castwright](https://github.com/castwright/castwright/issues).
