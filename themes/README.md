# Themes

A theme restyles Castwright's control page (and the desk, once it lands). It's one file,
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
- **`[fonts]`**: `ui` (`--cw-font`) and `mono` (`--cw-font-mono`). Each is a list of 1 to 10
  families. Names are letters, digits, spaces, `-` and `_`. Fonts have to be installed on the
  machine showing the page; a theme can't download one.
- **`[radii]`**: `panel` (`--cw-radius`) and `control` (`--cw-radius-control`).
- **`[spacing]`**: `gap` (`--cw-gap`, between panels) and `pad` (`--cw-pad`, inside them).
  Lengths are `0`, `px` up to 64, or `rem`/`em` up to 4.

An unknown token is an error, not a silent no-op, so a typo doesn't look like a theme that
"doesn't work".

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

## Share one

Send the `.cwtheme.toml` file. Whoever gets it drops it in their themes folder. A catalog
repo people can submit to and browse from the desk comes later (castwright/castwright#167).
