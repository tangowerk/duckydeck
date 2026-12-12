<div align="center">

# luneodeck

**The Elgato Stream Deck + on the Linux desktop.**

8 keys, 4 dials and the touch strip – your actions, your scripts, live state on the keys.
Runs on its own; with [luneo](https://github.com/tangowerk/luneo) it becomes part of the desktop.

*Plug it in – it works.*

[![Release](https://img.shields.io/github/v/release/tangowerk/luneodeck)](https://github.com/tangowerk/luneodeck/releases/latest)
![Platform](https://img.shields.io/badge/platform-Linux%20%2F%20Wayland-blue)
![Rust](https://img.shields.io/badge/made%20with-Rust-orange)
![License](https://img.shields.io/badge/license-MIT-green)

<img src="docs/screenshots/deck-page1.png" width="420" alt="Page 1: workspaces, launchers and the playing media on the touch strip">
<img src="docs/screenshots/deck-page2.png" width="420" alt="Page 2: media keys, capture tools and folders">

</div>

> luneodeck was called **duckydeck** and was built for Omarchy. It is now a standalone
> Linux app; on the first start it copies `~/.config/duckydeck` to `~/.config/luneodeck`.

## Highlights

- 🎛️ **Dials that mean something.** Volume, mic, brightness, workspaces – and **per-app volume**: press and turn to pick a playing app, turn to set its level, press to mute it.
- 📺 **A useful touch strip.** Shows the dial levels or the playing media with progress; swipe to change pages.
- 🔁 **Smart profiles.** Pages and folders as plain TOML, reloaded on save; automatic switching by the focused window (Hyprland).
- ⚡ **Live keys.** Keys show state: current audio output, Bluetooth device, active power profile …
- 🧱 **Multi actions and toggles.** Sequences with delays, keys that alternate between two actions.
- 📜 **Your own scripts.** Drop an executable into `~/.config/luneodeck/scripts/` and it becomes a key or dial action that can update its own label, icon and level.
- 🎨 **Your colors.** A small `theme.toml` (or none: a built-in dark theme), any fontconfig font.
- 🪶 **Small and quiet.** One Rust daemon, ~14 MB RAM, events instead of polling, no network, no telemetry, no root.

Supported devices: every Elgato Stream Deck – Mini (all revisions), Stream Deck Original
and MK.2, XL, Neo, Pedal, Stream Deck + and + XL, and the modules. Each model family has a
built-in profile; your profiles name the model they are made for (`device = "mk2"`, `"mini"`,
`"xl"`, `"neo"`, `"pedal"`, `"plus"` – the default – or `"plus_xl"`). Decks without dials
get volume, mute and brightness as keys; the Neo's touch keys turn the pages.
Window and workspace actions need Hyprland; everything else works on any Wayland desktop.
Audio (volume, microphone, app volume) talks to PipeWire directly over its PulseAudio
socket (`pipewire-pulse`, or PulseAudio itself) – no `pactl`/`wpctl` processes. Session,
power, brightness, Bluetooth and power-profile keys and luneodeck's own notifications go
over D-Bus (logind, BlueZ, power-profiles-daemon, the notification server) – no
`loginctl`, `systemctl`, `brightnessctl`, `bluetoothctl`, `powerprofilesctl` or
`notify-send` processes.

## Install

Arch Linux: download `luneodeck-<version>-1-x86_64.pkg.tar.zst` from the
[latest release](https://github.com/tangowerk/luneodeck/releases/latest) and install it:

```bash
sudo pacman -U luneodeck-<version>-1-x86_64.pkg.tar.zst
```

The package is unsigned, so pacman only installs it from a local file. It replaces
duckydeck if that is installed.

Then plug the deck in (or replug it). That's all: the package ships a udev rule
(access without root, starts the daemon on plug-in) and a systemd user service
for every user. You get a “Stream Deck + connected” notification. Actions whose
programs or system services are missing (see the optional dependencies) show a warning icon.

## Use

- **Touch strip:** swipe left/right to change the page.
- **Editor:** `luneodeck edit` opens the graphical editor. Click a key or dial (or press
  it on the deck – the deck runs no actions while the editor is open), then double-click
  an action to put it there (or drag it); drag keys to swap them. Label and parameters
  are in the inspector on the right. Keyboard: arrows select, `/` searches, Enter puts
  the picked action or opens a folder, Del clears, Ctrl+C/X/V copy, cut (move) and
  paste, Ctrl+Z/Y undo and redo, Esc goes back. Changes are written to your profile
  right away and the deck follows. Folder, profile, app and audio-app parameters are
  picked from a list; a new folder key gets a new empty folder. Multi and toggle keys
  list their steps or states: add the action picked in the library, waits, arguments as
  `n = 3`, and labels for toggle states. Drag the page buttons to reorder pages; an open
  folder can be renamed (keys that open it follow) or deleted. The *Profile* tab renames the profile, sets the window match for the automatic
  switch, creates profiles (empty or as a copy) and deletes them (Ctrl+Z brings them back).
  *Icon → Choose…* searches the built-in icons, your own and installed icon libraries
  (Tabler Icons and Lucide, downloaded on request with the buttons in the picker or
  `luneodeck icons library install <id>`); *Import file…* adds an SVG or PNG through the desktop's
  file dialog (xdg-desktop-portal).
- **CLI:**

```
luneodeck status                 # device, profile, page, brightness
luneodeck profile <name>         # switch profile
luneodeck page <n>               # open page n
luneodeck brightness <0-100>
luneodeck edit                   # graphical editor
luneodeck check                  # validate your config without restarting
luneodeck export default > ~/.config/luneodeck/profiles/mine.toml
luneodeck edit <profile> set 1 key 2 '{"action":"system.lock"}'
luneodeck reload
```

Add `--json` for machine-readable output; `luneodeck help` lists every command.

## Configure

Everything lives in `~/.config/luneodeck/` and reloads when you save. An invalid
file shows a notification with file and line; the last valid config stays active.

`config.toml` (all optional):

```toml
brightness = 60           # 0-100
screensaver_minutes = 10  # dim after inactivity, 0 = never
profile = "default"       # profile when no window rule matches
font = "Inter"            # label font (fontconfig name), default: sans-serif
```

A profile is `profiles/<name>.toml`. Start from the built-in one
(`luneodeck export default`), see [examples/profiles/default.toml](examples/profiles/default.toml):

```toml
name = "Coding"
match = { class = "^(Alacritty|kitty|com.mitchellh.ghostty)$" }   # optional, regex

[[pages]]
keys = [
  { action = "window.workspace", args = { n = 1 } },
  { action = "launcher.terminal" },
  { action = "structure.folder", args = { folder = "power" }, label = "Power" },
  {},                                                    # empty key
]
dials = [{ action = "media.volume", args = { step = 5 } }]

[folders.power]
keys = [{ action = "system.lock" }, { action = "system.suspend" }]
```

### Automatic profile switching

A profile with `match = { class = "…", title = "…" }` becomes active while a
matching window has focus (all given regexes must match; the first profile by
file name wins). Otherwise the deck shows `profile` from `config.toml`, or the
profile you picked last with the CLI.

### Theme

`theme.toml` sets the key colors; without it a built-in dark theme is used.
Only `background` and `foreground` are required, the rest is derived. Examples
are in [examples/themes/](examples/themes/); a `colors.toml` of an Omarchy theme
works as it is.

```toml
background = "#17120f"
foreground = "#eadbcc"
accent = "#ff8a3d"        # optional: lighter_background, muted, red, mode = "light"
```

### Actions

| Group | Actions |
|---|---|
| `system` | `lock`, `suspend`, `reboot`, `shutdown`, `logout`, `bluetooth`, `power_profile`, `keyboard_backlight` |
| `capture` | `screenshot`, `color_picker`, `ocr`, `qr` |
| `launcher` | `terminal`, `browser`, `files`, `app` (`app = "<desktop-entry id>"`, e.g. `"org.gnome.Calculator"`) |
| `window` (Hyprland) | `workspace`, `move_to_workspace`, `close`, `float`, `fullscreen`, `pseudo`, `split`, `focus`, `move`, `scratchpad`, `to_monitor`, `equalize`, `dispatch` |
| `media` | `play_pause`, `next`, `previous`, `output_switch`, `volume_up`, `volume_down`, `mute`, `mic_mute` (keys); `volume`, `mic`, `app_volume` (dials) |
| `display` | `brightness_up`, `brightness_down` (keys); `brightness` (dial) |
| `window` (dial, Hyprland) | `workspace_scroll` |
| `structure` | `folder`, `page`, `back`, `profile`, `multi`, `toggle`; `page_scroll` (dial) |
| `script` | your own scripts, see below |

Arguments of each action are documented in [actions/catalog.toml](actions/catalog.toml).
`system.reboot`, `system.shutdown` and `system.logout` need a long press.

Multi and toggle keys wrap other actions:

```toml
# Runs the steps in order.
{ action = "structure.multi", label = "Focus", args = { steps = [
    { action = "launcher.terminal" },
    { delay_ms = 300 },
    { action = "window.workspace", args = { n = 3 } },
] } }

# Alternates between two actions; the key shows what the next press does.
{ action = "structure.toggle", args = { states = [
    { action = "structure.profile", args = { profile = "coding" }, label = "Coding" },
    { action = "structure.profile", args = { profile = "default" }, label = "Default" },
] } }
```

### Script actions

Every executable file in `~/.config/luneodeck/scripts/` becomes an action `script.<file name>`. The first start puts a commented `hello` example there to start from; more in `/usr/share/doc/luneodeck/examples/scripts/`.

```sh
#!/bin/sh
# luneodeck-label: Hello
# luneodeck-icon: script
read -r event                       # {"event":"press","args":{}}
case "$event" in
  *'"press"'*) echo "{\"label\":\"$(date +%H:%M)\"}" ;;   # updates the key
esac
```

- The deck sends one JSON line per event on stdin: `init`, `press`, `long_press`, and `twist` with `delta` on dials.
- Each JSON line on stdout updates the key: `label`, `icon`, `state` (highlight), `value` (dial level 0–100); `null` resets a field.
- Header lines: `# luneodeck-slot: dial` for dials, `# luneodeck-persistent: true` to keep one process running that gets every event and can update the key whenever it likes.

## Disable or remove

```bash
systemctl --user mask --now luneodeck   # stop for good (disable has no effect, it is enabled globally)
sudo pacman -R luneodeck
```

## Develop

```bash
systemctl --user stop luneodeck
cargo run -p luneodeckd -- --debug
LUNEODECK_FAKE_DEVICE=1 cargo run -p luneodeckd   # no device: renders to $XDG_RUNTIME_DIR/luneodeck/fake/deck.png
                                                  # (or a model id: =mk2, =plus_xl …)
scripts/check.sh                                  # fmt + clippy + tests
scripts/gui-test.sh start                         # editor in a headless sway (needs sway, grim, wtype)
```

Package: [packaging/PKGBUILD](packaging/PKGBUILD).

## License

MIT. Icons: [Tabler Icons](https://tabler.io/icons) (MIT). The editor uses
[Slint](https://slint.dev) under the Slint Royalty-free License 2.0.
