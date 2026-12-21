# umbriel-switcher

An **rcmd-style visual window switcher** with live window previews for the [Umbriel](https://github.com/noctalia-dev/umbriel) Wayland compositor.

**[Website & Interactive Demo →](https://litenull.github.io/umbriel-switcher/)**

![umbriel-switcher demo](./demo.gif)

Hold your **Right Super** key for an instant (`0 ms`) HiDPI overlay showing live previews of every open window across all workspaces, then tap the **first letter of an app's name** to jump straight to it — or press the same letter again to cycle through matching windows.

---

## Features

- **Instant `0 ms` right-side trigger:** Uses your **Right Super** key (`Super_R`, including laptops where the right-side key emits `Super+Shift+F23`) so the switcher opens immediately with zero overlap against your Left Super compositor shortcuts.
- **rcmd-style first-letter switching:** Type `S` for Slack, press `S` again to cycle to Spotify (`S · 1/2` → `S · 2/2`), type `C` for Code — release Right Super to switch.
- **Direct socket IPC & low-latency rendering:** Talks straight to `$UMBRIEL_SOCKET` (<1 ms), reuses double-buffered Wayland SHM pools and pre-rounded thumbnail caches, and presents Frame 1 before refreshing live captures.
- **Live window previews across all workspaces:** Captures off-workspace and active windows via Wayland `ext-image-copy-capture` + `ext-foreign-toplevel-list`, with an in-memory thumbnail cache for instant pop-in and staggered async refresh.
- **Optional Left Super / Right Alt modes:** Prefer `left_super` or `right_alt`? Configure `hold_delay_ms` (e.g. `200`), `double_tap_window_ms` for instant tap-then-hold, and arrow pass-through so normal chords stay untouched.
- **Safe shortcut suppression:** Temporarily enters an empty Umbriel submap and binds `zwp_keyboard_shortcuts_inhibit_manager_v1` while open so global `Mod+<letter>` binds never fire accidentally. Always cleans up on hide, `SIGINT`, `SIGTERM`, or panic.
- **Native, lightweight, zero C dependencies:** Pure Rust (`wayland-client`, `tiny-skia`, `cosmic-text`, `resvg`, `png`). HiDPI-aware (`wl_output` scale), XKB layout-aware, `keyd`-aware, and handles USB keyboard/mouse hotplug automatically.

---

## Controls

| Action | Behavior |
| --- | --- |
| **Hold `Right Super`** | Open switcher HUD instantly (`0 ms`) |
| **`A`–`Z` / `0`–`9`** | Highlight matching app; press same key again to cycle collisions |
| **Release `Right Super`** | Focus selected window (or close without switching if none selected) |
| **`Enter`** or **Left-click card** | Focus immediately and close |
| **`Tab` / `Shift+Tab`** | Step through all windows |
| **Arrow keys** | Pass through to Umbriel if nothing selected yet; navigate grid once a card is selected |
| **`Backspace`** | Clear current selection / filter |
| **`Esc`** | Cancel and close without switching |

---

## Requirements

- **Compositor:** [Umbriel](https://github.com/noctalia-dev/umbriel) (1.0+)
- **Input permissions:** Your user must be in the `input` group so `umbriel-switcher` can observe modifier press/release events from `/dev/input/event*`:

```bash
sudo usermod -aG input "$USER"
# Log out and back in for group membership to take effect
```

---

## Installation

### From source (Cargo)

Requires Rust 1.80+ (no C system libraries needed):

```bash
cargo build --release
install -Dm755 target/release/umbriel-switcher ~/.local/bin/umbriel-switcher
```

### Nix Flake

```bash
nix build
# or run directly
nix run
```

---

## Autostart & Backdrop Blur

### Systemd user service (recommended)

```bash
install -Dm644 systemd/umbriel-switcher.service ~/.config/systemd/user/umbriel-switcher.service
systemctl --user daemon-reload
systemctl --user enable --now umbriel-switcher.service
```

The provided unit binds to `umbriel-session.target` and restarts automatically on failure. Alternatively, add `"umbriel-switcher"` to `autostart` in `~/.config/umbriel/config.toml`.

### Optional Umbriel backdrop blur & dim

Add a layer rule to `~/.config/umbriel/config.toml` for frosted glass blur and subtle background dimming:

```toml
[[layer_rule]]
match.namespace = "^umbriel-switcher$"
blur = true
blur_ignore_alpha = 0.5
dim_behind = 0.25
```

---

## Configuration

Copy [`config.example.toml`](./config.example.toml) to `~/.config/umbriel-switcher/config.toml`:

```toml
# Trigger modifier key: "right_super" (default), "left_super", "right_alt", or "both_super"
trigger_key = "right_super"

# Hold duration (ms) before showing the HUD (0 ms = instant).
# If using "left_super", set e.g. hold_delay_ms = 200 and double_tap_window_ms = 280.
hold_delay_ms = 0
double_tap_window_ms = 0

# Pressing Arrow / Shift+Arrow while no card is selected dismisses the HUD and runs
# Umbriel's native arrow focus/move action.
arrow_passthrough_when_unselected = true

# Card ordering: "app" (alphabetical by app name), "workspace", or "mru"
sort_mode = "app"

# Maximum number of window preview cards per row (1..=6)
max_columns = 4

# Show workspace badge (e.g. W1, W2, W3) and active green dot on each card
show_workspace_badge = true

# Enter a temporary empty Umbriel submap while open so Mod+<letter> binds never fire
suppress_compositor_binds = true
submap_name = "umbriel-switcher"

# Optional custom display names by app_id (case-insensitive)
[app_names]
# "zen-beta" = "Zen"

# Optional custom single-character shortcut overrides by app_id
[app_keys]
# "com.mitchellh.ghostty" = "T"
```

---

## CLI Usage

```bash
# Run the background daemon
umbriel-switcher

# Override config options from CLI
umbriel-switcher --config ~/.config/umbriel-switcher/config.toml \
                 --key right_super \
                 --hold-ms 0 \
                 --sort app

# Open once immediately (useful for testing or binding to a custom shortcut)
umbriel-switcher --once

# Capture live windows and export a static PNG preview of the HUD
umbriel-switcher --dump-preview /tmp/preview.png --preview-key s

# Regenerate the synthetic dummy-app demo GIF
umbriel-switcher --render-demo-frames /tmp/demo-frames
gifski --fps 20 --width 1080 --quality 92 -o demo.gif /tmp/demo-frames/frame_*.png
```

---

## Troubleshooting

- **HUD doesn't open when holding the trigger key:** Verify your user is in the `input` group (`id`) and check daemon logs (`journalctl --user -u umbriel-switcher -f`). When `keyd` is running, `umbriel-switcher` automatically watches `keyd virtual keyboard`.
- **No Right Super key on your keyboard?** Set `trigger_key = "right_alt"` (with `hold_delay_ms = 0`) or `trigger_key = "left_super"` (with `hold_delay_ms = 200` and `double_tap_window_ms = 280` for tap-then-hold).
- **Stuck submap after a hard `SIGKILL`:** Run `umbriel msg submap reset`. Normal exit, `SIGINT`, `SIGTERM`, and panics reset it automatically.

---

## License

MIT
