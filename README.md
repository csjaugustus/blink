<div align="center">

<img src="images/blink.svg" alt="blink" width="160">

# blink

**A scrolling window manager and a keyboard mouse in one app, for macOS.**

[Install](#installation) · [Usage](#usage) · [Configuration](CONFIGURATION.md) · [Scripting](SCRIPTING.md) · [Architecture](ARCHITECTURE.md)

</div>

---

blink lays your windows out side by side on an endless horizontal strip. Your display is a viewport onto that strip: switch windows and the strip slides the one you want into view at full size. Opening a new window adds a column instead of shrinking the ones you have, so a single laptop screen gives you as much room as you need.

It's free, open source under the MIT license, and you're welcome to use it, fork it, and change it however you like.

## What makes it different

Driving a Mac entirely from the keyboard usually takes two apps: a window manager to arrange windows, and a separate keyboard-mouse tool to click things. Each has its own shortcuts, settings and view of the screen. blink is both, built as one program:

- **The strip** arranges every window on an endless horizontal strip, controlled with <kbd>⌃⌥</kbd> shortcuts.
- **Point mode** lets you click anything on screen in three keystrokes, or jump to labelled buttons and links.
- **They work together.** Window shortcuts keep working while point mode is on, hint labels follow you as you move between windows, and both are configured and scripted from the same file.

## Why blink

- **Instant by default.** Animations are off out of the box, so windows appear the moment you ask for them.
- **One screen is enough.** Each workspace is its own strip that you can extend as far as you like. You get the room of several monitors without the hardware, the cables, or the neck-turning.
- **Stable layouts.** New windows never resize existing ones, and unplugging an external display doesn't scramble your layout.
- **Keyboard-first, mouse optional.** Every action has a shortcut, and point mode lets you aim and click anywhere on screen from the keyboard.

## Features

### Scrolling strip and workspaces

- Move left and right within a workspace's strip, and up and down between workspaces. Both wrap around.
- Navigate with keyboard shortcuts or four-finger trackpad swipes.
- Each workspace has its own strip, and each display numbers its own workspaces from 1. Numbered shortcuts and up/down act on the focused display.
- Columns cycle through preset widths, can fill the screen, or can be centred. Windows can be stacked inside a column.
- **Pinning:** keep one window fixed in a column on the left while the rest of the strip scrolls beside it.
- **Floating:** take any window out of the strip, or use window rules to make some apps always float (for example, a chat client).

### Strip map

Whenever you move, a small map at the bottom of the screen shows one icon per window, so you always know where you are on the strip. Moving between workspaces expands it to show every workspace, one row each.

### Point mode

Tap the left <kbd>⌘</kbd> key on its own to control the pointer from the keyboard.

- The screen is overlaid with a grid in which every cell has a two-letter label (row, then column). Type a label to move the pointer to the middle of that cell.
- The chosen cell is then subdivided to match the keyboard layout (<kbd>Q</kbd>–<kbd>P</kbd>, <kbd>A</kbd>–<kbd>;</kbd>, <kbd>Z</kbd>–<kbd>/</kbd>). A third key clicks that spot, or right-clicks it if you hold <kbd>⌘</kbd>. That makes most clicks three keystrokes.
- <kbd>Space</kbd> clicks, <kbd>⌘</kbd><kbd>Space</kbd> right-clicks, the arrow keys nudge the pointer (hold to accelerate), <kbd>Backspace</kbd> steps back, and <kbd>Esc</kbd> exits.
- Set `overlay = "hints"` to label each button and link in the focused window instead of showing a grid. Windows without accessible elements fall back to the grid.
- Set `show_grid = false` to hide the overlay but keep the keys working, or choose a `theme` such as `"matrix"` or `"matrix_rain"`.

### Scripting and integration

- **TOML or Lua configuration**, reloaded automatically when you save. See [CONFIGURATION.md](CONFIGURATION.md).
- **Embedded Lua runtime** (LuaJIT by default) for event hooks, custom key bindings, persistent state, and programmatic layout changes. Scripts run on their own thread, so they can never stall the window manager. See [SCRIPTING.md](SCRIPTING.md).
- **IPC and CLI:** `blink query` and `blink subscribe` expose live window-manager state as JSON, which makes it easy to drive status bars and other tools. See [QUERY_AND_SUBSCRIBE_FORMAT.md](QUERY_AND_SUBSCRIBE_FORMAT.md).

## Installation

blink requires macOS and Accessibility permission, which it needs in order to move and resize windows.

### Download

1. Download the latest DMG from [Releases](https://github.com/csjaugustus/blink/releases), open it, and drag **blink** into Applications.
2. Open blink. The app isn't notarized yet, so macOS will block it the first time. Go to **System Settings → Privacy & Security**, scroll down, and click **Open Anyway**.
3. Grant Accessibility access when you're prompted.

blink then runs from the menu bar and starts automatically at login. To update, replace the app and open it again.

### Homebrew

```sh
brew install csjaugustus/blink/blink
blink install && blink start
```

To update, run `brew upgrade blink && blink restart`.

### From source

```sh
git clone https://github.com/csjaugustus/blink.git
cd blink
cargo run                  # try it out
cargo install --path .     # install it
blink install && blink start   # run it as a login service
```

### Uninstall

```sh
/Applications/blink.app/Contents/MacOS/blink uninstall
```

Then move the app to the Bin.

## Usage

The default modifier is <kbd>⌃</kbd><kbd>⌥</kbd> (Control + Option). Add <kbd>⇧</kbd> to move the focused window instead of just moving focus.

| Shortcut | Action |
|---|---|
| <kbd>⌃⌥</kbd> <kbd>←</kbd> / <kbd>→</kbd> | Focus the previous or next window. On a floating window, this returns it to the strip. |
| <kbd>⌃⌥</kbd> <kbd>↑</kbd> / <kbd>↓</kbd> | Go to the previous or next workspace that has windows |
| <kbd>⌃⌥⇧</kbd> <kbd>←</kbd> / <kbd>→</kbd> | Move the window along the strip |
| <kbd>⌥</kbd> <kbd>1</kbd>–<kbd>9</kbd> | Go to workspace 1–9. Add <kbd>⇧</kbd> to take the window with you. |
| <kbd>⌃⌥</kbd> <kbd>R</kbd> | Cycle the column width, up to full width |
| <kbd>⌃⌥</kbd> <kbd>F</kbd> | Fill the screen |
| <kbd>⌃⌥</kbd> <kbd>C</kbd> | Centre the window |
| <kbd>⌃⌥</kbd> <kbd>P</kbd> | Pin the window to the left, or unpin it |
| <kbd>⌃⌥</kbd> <kbd>T</kbd> | Float the window, or put it back in the strip |
| <kbd>⌃⌥</kbd> <kbd>Q</kbd> | Quit blink |
| <kbd>⌘</kbd> (tap alone) | Enter point mode |

Every binding and option can be changed in the config file. See [CONFIGURATION.md](CONFIGURATION.md) for the full reference, and [`blink.example.toml`](blink.example.toml) for a starting point.

## Under the hood

blink is a native Rust program built on top of the [Bevy](https://bevyengine.org) Entity Component System. Windows, displays, and workspaces are plain components, layout is computed by small reactive systems, and macOS is only called when the state actually changes. The layout logic is covered by a large suite of harness-driven integration tests that run against a mock window manager, with no live desktop needed. [ARCHITECTURE.md](ARCHITECTURE.md) has the details.

## Contributing

Issues and pull requests are welcome. Before you submit a change, please run:

```sh
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

## License and acknowledgements

blink is released under the [MIT License](LICENSE.txt).

blink is a fork of [Paneru](https://github.com/karinushka/paneru) by karinushka. Thanks to Paneru and its contributors for the foundation this project builds on.
