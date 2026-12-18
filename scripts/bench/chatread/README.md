# Chat readback for live tests

A plugin saying "sent" isn't proof a message reached the chat. This reads both chats the way a viewer does, from any machine, with no credentials, so a live test can check every line it sent actually landed — once, on the right platform.

```bash
python3 -I chatread.py twitch iammrcupp twitch.log          # anonymous IRC (justinfan)
python3 -I chatread.py youtube <video id> youtube.log       # the public live-chat page and its feed
```

Each line is `<unix time>\t<platform>\t<author>\t<text>`. The Twitch reader reconnects on its own; the YouTube one stops when the chat ends. Start the YouTube reader once the engine's broadcast id is known (duplexchat's `chat.target.get` names it as `castwright-youtube:<id>` while live).

Two limits that refuse a whole send (nothing goes to either platform): YouTube chat lines over **200** characters, and YouTube titles over **100**. Check the reply, not the exit code.

First used on the 2026-12-18 overnight run: 8 of 8 lines landed on both chats; it also caught the test opener that had been refused for length on earlier runs.
