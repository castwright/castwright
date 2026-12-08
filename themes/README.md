# Themes

A theme restyles Castwright's control page and the desk. It's one file,
`<id>.cwtheme.toml`: some metadata, a handful of design tokens, and optionally a little CSS.
Themes are meant to be shared, so a theme is data, never script. The engine checks every
theme before it'll serve one, and a theme that fails says why instead of loading.

`dark` and `light` in this folder are built in. They're the control page's own two looks, so
they're also the best starting point.

## Make one

1. Copy a built-in into your themes folder and give it a new name. The file name is the
   theme's id: lowercase letters, digits and `-`.

   | Platform | Themes folder |
   |---|---|
   | Linux | `~/.config/castwright/themes/` (or `$XDG_CONFIG_HOME/castwright/themes/`) |
   | macOS | `~/Library/Application Support/castwright/themes/` |
   | Anywhere | whatever `CASTWRIGHT_THEMES_DIR` points at |

   ```sh
   mkdir -p ~/.config/castwright/themes
   cp themes/dark.cwtheme.toml ~/.config/castwright/themes/midnight.cwtheme.toml
   ```

2. Edit it. Change the metadata, then the tokens. Anything you delete comes from the `base`
   theme, so a theme can be five lines long.
3. Reload the control page and pick it from the menu in the top bar. The engine reads the
   folder on every request, so there's no restart. If it isn't in the menu, the page says what's
   wrong with it.

## The file

```toml
name = "Midnight"          # what the menu shows
author = "Your Name"
version = "1.0.0"
license = "CC-BY-4.0"      # how others may use it
description = "Deep blue, easy on the eyes."
base = "dark"              # dark or light: the colour scheme, and where missing tokens come from
css = """
.brand { letter-spacing: .1em; }
"""                        # optional; top-level, so it goes above the first [table]

[colors]
bg = "#0b1020"
accent = "rgb(120, 160, 255)"

[fonts]
ui = ["IBM Plex Sans", "sans-serif"]

[radii]
panel = "12px"

[spacing]
gap = "1rem"
```

Each token sets one `--cw-*` CSS variable:

- **`[colors]`**, each `--cw-<name>`: `bg`, `panel`, `border`, `fg`, `muted`, `control-bg`,
  `control-border`, `control-hover`, `accent`, `accent-soft`, `danger`, `danger-soft`,
  `warning`, `warning-soft`, `warning-border`, `ok`, `ok-soft`, `backdrop`, `shadow`, `track`,
  `live`, `live-deep`, `on-live`, `meter-ok`, `meter-warn`, `meter-hot`. Write them as `#hex`,
  `rgb()`, `rgba()`, `hsl()`, `hsla()` or `transparent`.
- **Overlay colours**, also in `[colors]`: `overlay-bg` (behind an alert or a panel on stream;
  usually a bit see-through), `overlay-fg` (text on it), `overlay-accent` (highlights), and the
  platform badges `twitch` and `youtube`. The badges default to Twitch purple (`#9146ff`) and
  YouTube red (`#ff0000`).
- **`[fonts]`**: `ui` (`--cw-font`), `mono` (`--cw-font-mono`) and `overlay`
  (`--cw-font-overlay`, the font on stream). A theme that sets `ui` but not `overlay` gets its
  `ui` font on stream too. Each is a list of 1 to 10 families. Names are letters, digits, spaces, `-` and `_`. Fonts have to be installed on the
  machine showing the page; a theme can't download one.
- **`[radii]`**: `panel` (`--cw-radius`) and `control` (`--cw-radius-control`).
- **`[spacing]`**: `gap` (`--cw-gap`, between panels) and `pad` (`--cw-pad`, inside them).
  Lengths are `0`, `px` up to 64, or `rem`/`em` up to 4.

An unknown token is an error, not a silent no-op, so a typo doesn't look like a theme that
"doesn't work".

A theme written before a token existed still works: tokens it leaves out come from its `base`.
So a theme made before the overlay tokens wears the built-in dark or light overlay colours.

## On stream

Overlay pages wear the engine's **active theme**. It's `dark` until you pick another, and the
engine remembers the pick in a `.active` file in the themes folder. Pick it with
`POST /themes/active` `{"id": "midnight"}` or `themes.use`.

An overlay page loads the active theme's variables from `/themes/active.css`, then listens on
`/ws` for `themes.active`. That event comes when someone picks another theme or reinstalls the
active one. On it, the page fetches `/themes/active.css` again, so the look changes on stream
with no reload. A hand edit to the file in the themes folder shows on the overlay's next fetch.
If the active theme breaks after it was picked, `/themes/active.css` serves its base built-in,
with a comment at the top saying why, so an overlay never goes unstyled.

`active` is taken by that address, so no theme can be called `active`.

**The overlay token may read `/themes/active.css`** and hears `themes.active`. Overlay pages and
browser sources carry that token, and the stylesheet holds nothing secret: it's colours, fonts and
CSS the engine has already checked. The overlay token can't list, read, pick or install themes.

### Overlay pages

The engine serves its own overlay pages at `/overlays/<name>` (`GET /overlays` lists them and
their options). Each loads the active theme last, so a theme's CSS block can restyle any
`.cw-*` class on them. The gifter leaderboard uses `.cw-leaderboard`, `.cw-heading`, `.cw-row`
(plus `.cw-twitch` or `.cw-youtube`), `.cw-rank`, `.cw-badge`, `.cw-name`, `.cw-count` and
`.cw-footnote`, the all-time note that YouTube counts start when Castwright did. Hide that
note with `.cw-footnote { display: none }`.

The alert box (`/overlays/alerts`) uses `.cw-alert`, `.cw-alert-kind`, `.cw-alert-text`,
`.cw-alert-message`, `.cw-alert-time` and `.cw-alert-bar`. The box also carries its platform
(`.cw-twitch`, `.cw-youtube`, `.cw-external`) and kind (`.cw-kind-gift`, `.cw-kind-raid`, …), so
a theme can give one kind its own look. Its accent is `--cw-alert-accent`.

The goal bar (`/overlays/goal?id=…`) uses `.cw-goal`, `.cw-goal-label`, `.cw-goal-numbers`,
`.cw-goal-track` and `.cw-goal-fill`. The bar fills in `--cw-overlay-accent`. When it reaches
its target, `.cw-goal` gains `.cw-goal-done`, so a theme can style a finished goal.

The end-of-stream credits (`/overlays/credits`) use `.cw-credits` (the frame),
`.cw-credits-roll` (what moves), `.cw-credits-title`, `.cw-credits-group` (plus
`.cw-group-gifts`, `.cw-group-subs`, `.cw-group-cheers`, `.cw-group-super_chats`,
`.cw-group-tips` or `.cw-group-raids`), `.cw-credits-heading`, `.cw-credits-names` and
`.cw-credits-name` (plus `.cw-twitch`, `.cw-youtube` or `.cw-external`, and `.cw-anonymous`).
Headings are in `--cw-overlay-accent`. The roll moves by a transform the page sets, so a theme
shouldn't set `transform` on `.cw-credits-roll`.

The ticker (`/overlays/ticker`) uses `.cw-ticker` (plus `.cw-ticker-rotate` or
`.cw-ticker-scroll`), `.cw-ticker-track`, `.cw-ticker-item` (plus `.cw-slot-follow`,
`.cw-slot-sub`, `.cw-slot-gift`, `.cw-slot-cheer`, `.cw-slot-super_chat`, `.cw-slot-raid` or
`.cw-slot-tip`, and `.cw-twitch`, `.cw-youtube` or `.cw-external`), `.cw-ticker-label`,
`.cw-ticker-name` and `.cw-ticker-detail`. In rotate, the item showing has `.cw-on`. In scroll,
the track moves by an animation the page times, so a theme shouldn't set `transform` or
`animation` on `.cw-ticker-track`.

The counter strip (`/overlays/counters`) uses `.cw-counters`, `.cw-counters-title`,
`.cw-counters-list`, `.cw-counter` (plus `.cw-counter-twitch`, `.cw-counter-youtube` or
`.cw-counter-total`), `.cw-counter-name` and `.cw-counter-value`. The total is in
`--cw-overlay-accent`. It reads `viewers.*`, which stays off air until `[data] on_air` names it.

## What the CSS can't do

The CSS block is for small touches the tokens don't cover. It's checked so that a theme
from a stranger can't phone home, track whoever uses it, or run anything:

- `url()` only with an inline `data:image/png`, `jpeg`, `gif` or `webp`. Nothing remote and no SVG.
- No `@import`, `image-set()`, `src()`, `expression()`, `javascript:`, `behavior` or
  `-moz-binding`.
- No backslash escapes and no `<`, so nothing can be smuggled past these checks or out
  of the style element.
- 16 KiB at most. The whole file is 64 KiB at most.

The control page's content security policy blocks remote loads as well, so these checks aren't
the only thing standing between a theme and the network.

## In the desk

**Theme…** in the desk's top bar lists the engine's themes. Picking one shows it straight away;
**Use this theme** keeps it, **Cancel** puts the old one back. The choice is remembered on that
desk, stylesheet included, so the desk opens in its theme before it's connected. **System** drops
the theme and follows the computer's light or dark setting.

- **Add a theme:** drop a `.cwtheme.toml` on the dialog, choose one, or paste its web address
  and **Fetch**. The engine checks it by the rules above. A good one is shown at once and saved
  to the engine's themes folder when you add it; a bad one isn't shown, and the dialog lists
  every reason. A web address has to be `http(s)` and the site has to allow downloads from apps
  (raw GitHub files do).
- **Export…** saves the picked theme's file as written: to `Downloads` from the desk app (never
  over a file that's there), or as a download in a browser.
- **Edit a copy…** opens the token editor on every value of the picked theme: colours (with a
  colour well for hex), fonts, corners, spacing and the extra CSS. Each change is checked by the
  engine and previewed; a value it refuses is explained instead of shown. **Save** writes it to
  the themes folder as a new user theme. **Edit…** does the same in place for a user theme.

## Over the API

All of these need the API token, like every other control route, except that the overlay token
may read `/themes/active.css`.

| HTTP | WebSocket | |
|---|---|---|
| `GET /themes` | `themes.list` | every theme, with `problems` for the broken ones |
| `GET /themes/<id>.css` | | a good theme as a stylesheet |
| `GET /themes/active.css` | | the active theme as a stylesheet; the overlay token may read it too |
| `GET /themes/active` | `themes.active` | the active theme's id |
| `POST /themes/active` `{id}` | `themes.use` `{id}` | make a good theme the active one |
| `GET /themes/<id>.cwtheme.toml` | | the file as written, to share |
| | `themes.get` `{id}` | one theme in full: its file, every `--cw-*` value and the token list |
| `POST /themes/check` | `themes.check` `{id, text}` | would it pass? `ok`, `problems`, and the `stylesheet` it makes |
| `POST /themes/install` | `themes.install` `{id, text, replace}` | check it and save it to the themes folder |

`check` answers a bad theme with `ok: false` and the reasons, not an error. `install` refuses a
bad theme (422), an id that's taken unless `replace` is set (409), and a built-in's id. A
successful install sends a `themes.changed` event to every client. Picking the active theme, or
reinstalling it, sends `themes.active` `{id}` to every client, overlays included. `GET /themes`
also says which theme is `active`.

## Share one

Send the `.cwtheme.toml` file. Whoever gets it adds it from the desk or drops it in their themes
folder. A catalog repo people can submit to and browse from the desk comes later
(castwright/castwright#167).
