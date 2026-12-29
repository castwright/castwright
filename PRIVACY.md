# Privacy

Castwright is a streaming app that runs on your own computer. There's no Castwright account, no analytics and no telemetry.

## What it signs in to

When you sign in to Twitch, YouTube, StreamElements, Streamlabs, SoundCloud or Mixcloud, Castwright stores the sign-in token in your operating system's keyring on that machine. It uses the token only to talk to that platform's own API, for things like starting a broadcast, reading chat, showing alerts on your stream and uploading your recording.

## YouTube and Google

Castwright asks Google for access to your YouTube account (the `youtube` scope) so it can:

- create and run broadcasts, and change their title and description
- read live chat, Super Chats and new subscribers, and run polls
- read your viewer and subscriber counts
- upload your recording, if you set up an upload to YouTube

That data goes straight between your computer and Google. Castwright doesn't sell it or use it for ads. The one way it goes further is a plugin you've turned on: a plugin only gets what you granted it in the booth, and what it does with that is up to the plugin.

Castwright's use of information received from Google APIs follows the [Google API Services User Data Policy](https://developers.google.com/terms/api-services-user-data-policy), including the Limited Use requirements.

To revoke access, remove Castwright at [myaccount.google.com/permissions](https://myaccount.google.com/permissions), or delete the sign-in from your keyring.

## What it keeps on your computer

Castwright saves stream events (follows, subs, tips, Super Chats and so on) and how many messages each person sent, by name, so the hit list, credits, recaps and viewer points work. They stay on your computer. Chatter counts are kept until you delete them, unless you [set a limit or turn them off](docs/recap.md#how-long-the-counts-are-kept).

## Uploads

Nothing uploads until you add an upload to the config. Then your recording, its title and its description go to the sites you picked — YouTube, SoundCloud or Mixcloud — and nowhere else. See [Uploading recordings](docs/uploads.md).

## The event relay

If you run `castwright-relay`, it receives Ko-fi, Buy Me a Coffee and Patreon webhooks and queues them until your engine picks them up. It runs on a server you control and gets nothing from Google.

## Questions

Open an issue on [castwright/castwright](https://github.com/castwright/castwright/issues).
