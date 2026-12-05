# Configuration Guide

blink is configured via a TOML file *or* a Lua script — never both. By
default, it looks for the TOML configuration in the following locations (in
order):

1.  `$BLINK_CONFIG` (environment variable)
2.  `$HOME/.blink`
3.  `$HOME/.blink.toml`
4.  `$XDG_CONFIG_HOME/blink/blink.toml`

The configuration is automatically reloaded when the file is saved.

If an `init.lua` exists (see [Lua Scripting Guide](./SCRIPTING.md)), it takes over
completely and none of these TOML paths are read.

### The settings panel

**Settings…** in the menu bar menu opens a window for the common options:
behaviour, layout, appearance, the trackpad and the keyboard shortcuts. It is
only a view of the TOML file. Each change rewrites just that one key in place,
keeping every comment and every option the panel does not show, and is checked
to load before it is saved; clearing a text field removes the key, so blink's
default applies again (shown greyed out in the empty field). The file stays
the one source of truth, so editing it by hand, or having an agent edit it,
works as before, also while the panel is open: it re-reads the file whenever
it comes to the front. The panel is unavailable while an `init.lua` is in
charge.

---

## 1. Global Options (`[options]`)

General behavior settings for the window manager.

| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `focus_follows_mouse` | Boolean | `true` | If enabled, the window under the mouse cursor will automatically gain focus. |
| `mouse_follows_focus` | Boolean | `true` | If enabled, the mouse cursor follows focus when it changes via keyboard, to the window's own spot: wherever the cursor was last put on it (by point mode, or with the mouse where it rested or clicked), or its center the first time. A cursor only passing across a window on its way to another is not remembered, so clicking from one window to the next never leaves a window's spot at its edge. A window resized since gets the spot fitted to its new size: within 240 points of an edge the cursor keeps its distance from that edge (toolbars, sidebars and scroll bars stay put), and across the middle it scales. |
| `horizontal_mouse_warp` | Integer ``(-1, 1)`` | Off | If enabled, the mouse will warp to another screen above or below, when touching the left or right edge. The direction depends on the direction - a negative value will cause the left edge to warp to a screen above and the right edge to a screen below. This allows having horizontal positioning of displays while having them aligned in a virtual layout in macOS settings. The cursor lands at the *opposite* edge of the target display (preserving cursor flow), with the source's relative Y position. Carries pre-warp horizontal velocity to avoid a "standing start", and skips the warp when the equivalent Y has no position on the target — matching macOS's native side-by-side behavior for displays of unequal height. (inspired by https://github.com/mogenson/WarpMouse.spoon) |
| `horizontal_mouse_warp_offset` | Integer (px) | `0` | Vertical pixel offset applied to the `horizontal_mouse_warp` landing position, signed by warp direction. Positive values shift the cursor lower when warping to a display *below* (in macOS arrangement) and higher when warping to one *above*. Use to compensate for physical desk arrangement differing from the macOS arrangement (e.g. portrait monitor sitting physically higher or lower than the laptop). |
| `preset_column_widths` | Array (Float) | `[0.25, 0.33, 0.5, 0.66, 0.75, 1.0, 1.5, 2.0]` | Ratios of the screen width used by the `window_resize` command. Values above `1.0` create a horizontally scrollable oversized window. A workspace whose columns are chosen (menu bar **2 Columns** / **3 Columns**, or `window_columns_<count>`) steps through whole columns instead: a half or full with 2 columns, a third, two thirds or full with 3. Beside a pinned window it stops at the space the pin leaves, so with 3 columns it switches between a third and two thirds; the pinned window itself, and 2 columns, leave nothing to switch between. |
| `preset_stack_heights` | Array (Float) | `[0.25, 0.33, 0.5, 0.66, 0.75]` | Ratios of the viewport height used by the `window_vertical_resize` command. Only applies to windows inside a stack; every window in the column is kept at least 200px tall, so a ratio that would starve a neighbour is clamped. |
| `animation_speed` | Float | *None* | Speed of window animations. Windows move on a critically damped spring that never overshoots, and a key pressed mid-move bends the same motion toward the new target instead of restarting it. Comfortable range is from 8 (a move takes about 0.4 s) to 20 (about 0.17 s); 14 is a good start. Unset or set to a very high value to effectively disable animations. |
| `auto_center` | Boolean | `false` | Automatically center the focused window on the screen when switching focus. |
| `sliver_height` | Float (0.1–1.0) | `1.0` | Vertical ratio of off-screen windows kept visible to prevent macOS from relocating them. |
| `sliver_width` | Integer (px) | `5` | Horizontal width of off-screen windows kept visible. |
| `menubar_height` | Integer (px) | *Auto* | Manually override the detected macOS menubar height. |
| `window_hidden_ratio` | Float (0.0–1.0) | `0.0` | How much of a window can be hidden before it's forced into view on focus change. `0.0` = eager, `1.0` = lazy. |
| `window_resize_cycle` | Boolean | `true` | If disabled, `window_resize` and `window_shrink` (and their `window_vertical_*` counterparts) stop at the largest/smallest preset instead of cycling back. |
| `window_width_step` | Float (0.01–1.0) | `0.05` | Fraction of the display width that `window_wider` / `window_narrower` add or remove. |
| `window_height_step` | Float (0.01–1.0) | `0.1` | Fraction of the viewport height that `window_taller` / `window_shorter` add or remove from a stacked window. |
| `mouse_resize_modifier` | String | *None* | If enabled allows window resizing using mouse movement. For example `cmd + shift` will allow resizing of the window when holding those keys. Proximity of the pointer to left or right window edge determines which side will be adjusted. |
| `reap_empty_workspaces` | String | `false` | If enabled, a virtual workspace without any windows will be removed. |
| `disable_native_tabs` | Boolean | `false` | If enabled, blink will not auto-merge a window into a tab group with an existing same-app sibling that shares its frame. Merging happens when the window is created, and again for a background tab that the window server stops showing while a sibling of the same app holds the same frame — an app that hides its old tab a moment late would otherwise leave a column nothing can appear in. Use this if you find unrelated windows being grouped together. |
| `virtual_workspace_animations` | Boolean | `false` | If enabled, blink will animate virtual workspace swaps. Off by default, because people use virtual workspaces due to the slow animation of the native macOS workspaces. |
| `auto_fill_width` | Boolean | `false` | Keep a workspace's windows to its columns and the screen full. Windows that fill are a column wide (half the screen with 2 columns, a third with 3), and grow only into space that would otherwise be empty: one alone is full width, two in 3 columns are halves, but beside a full-width window they stay a column. They resize whenever windows come or go or the column count changes, so there is never a gap. A window you make full width on purpose (`window_resize` up to full, `window_fullwidth`) stays full; one you step wider or narrower, make several columns wide with `window_resize`, or that has a `width` rule, keeps its width, also when the column count changes. `window_resize` back down to a column makes it fill again, and `window_resetwidths` does the same for a window wider than it should be. |
| `insert_windows_mid_strip` | Boolean | `false` | When moving a window to another virtual workspace, insert it at the column matching its current on-screen position (keeping it where you see it and shifting the rest) instead of appending it to the end of the destination strip. |
| `create_virtual_workspace_automatically` | Boolean | `false` | Automatically creates a new virtual workspace when using `window_virtual_south `or Southward gesture controls. |

---

## 2. Padding (`[padding]`)

Sets the margins at the edges of the screen.

| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `top` | Integer (px) | `0` | Padding at the top of the screen. |
| `bottom` | Integer (px) | `0` | Padding at the bottom of the screen. |
| `left` | Integer (px) | `0` | Padding at the left edge. |
| `right` | Integer (px) | `0` | Padding at the right edge. |

---

## Columns (`[columns]`)

How many columns of the screen width a workspace is laid out in until you pick one for it (menu bar **2 Columns** / **3 Columns**, or `window_columns_<count>`), by the kind of screen it is on: the Mac's own, or an external monitor. A pick is remembered per workspace and per screen: one made on the laptop does not follow the workspace onto a monitor, and with several monitors each keeps its own. A workspace moving between screens follows each one's pick, or this default. Picks are kept across restarts.

| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `builtin` | Integer | `2` | Columns on the Mac's own screen. |
| `external` | Integer | `2` | Columns on an external monitor. |

**Example:**
```toml
[columns]
builtin = 2
external = 3
```

## 3. Swipe & Gestures (`[swipe]`)

Configure trackpad gestures and scroll-wheel window sliding.

| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `sensitivity` | Float (0.1–2.0) | `0.35` | Multiplier for swipe distance. |
| `deceleration` | Float (1.0–10.0) | `4.0` | Rate at which inertia slows down after a swipe. |
| `continuous` | Boolean | `true` | If `true`, the windows are allowed to fully move across the desktop, potentially exposing the empty desktop space. If `false`, the window strip will not move further than the left or right most window. This also affects the windows during keyboard focus - if `false` the left or right most windows will snap to the edge of display. |
| `snap` | Boolean | `false` | When a swipe or scroll comes to rest, settle the strip so the nearest column is flush left, centred or flush right. The glide is re-aimed as it slows, so it lands on that point instead of jumping to it. |

### `[swipe.gesture]`
| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `fingers_count` | Integer | *None* | Number of fingers for the swipe gesture. Set to 3 or more to enable. |
| `direction` | String | `"Natural"` | Direction of movement: `"Natural"` or `"Reversed"`. |
| `vertical` | Boolean | `true` | Interpret the vertical gestures with `fingers_count` or ignore them. Enabling this allows using vertical swipe gestures to change virtual desktops. |
| `paging` | Boolean | `false` | Focus one adjacent window for each horizontal gesture threshold instead of sliding the strip freely. |
| `page_distance_cm` | Positive float | `2.0` | Approximate horizontal finger travel in centimeters required for each page when `paging = true`. |
| `haptics` | Boolean | `true` | Emit a haptic pulse after each confirmed paging focus change. Set to `false` to disable pulses. |
| `pages_per_swipe` | Positive integer | *None* | The most windows one swipe (fingers down to fingers up) moves when `paging = true`. `1` makes every swipe exactly one press of the focus hotkey, however far it goes. |

When `fingers_count` is omitted or set below 3, blink does not intercept native macOS gestures. If macOS uses three-finger horizontal swipes for Spaces, prefer `[swipe.scroll]` with a modifier or configure a different finger count.

Paging estimates physical distance from the trackpad's reported device size. The centimeter threshold may feel slightly different across devices; adjust `page_distance_cm` to suit your trackpad. Haptics require compatible hardware and may be suppressed by macOS when fingers are no longer touching it.

To move one window at a time with the existing focus animation:

```toml
[swipe.gesture]
fingers_count = 3
paging = true
page_distance_cm = 2.0
haptics = true
```

Each additional 2 cm of horizontal finger travel selects another window. Haptics are on by default in paging mode; set `haptics = false` to disable the pulses while keeping the same paging behavior.

To make each swipe move exactly one window, like the focus hotkey, however long the swipe:

```toml
[swipe.gesture]
fingers_count = 4
paging = true
pages_per_swipe = 1
```

### `[swipe.scroll]`
| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `modifier` | String | `"alt"` | Modifier key(s) required to slide windows with the scroll wheel: `"alt"`, `"rcmd"`, `"ralt + cmd"`, `"lctrl + lalt + cmd"`, etc. |
| `window_step` | Boolean | `false` | Select one adjacent column per accepted wheel input. This uses the same focus commands as `window_focus_west` and `window_focus_east`. |
| `vertical_modifier` | String | *None* | Additional modifier key that, when held together with `modifier`, switches virtual workspaces vertically instead of scrolling horizontally. For example, if `modifier = "alt"` and `vertical_modifier = "shift"`, then `alt + scroll` slides windows horizontally and `alt + shift + scroll` switches virtual workspace rows. |

To select windows with Alt + mouse wheel, enable window steps:

```toml
[swipe.scroll]
modifier = "alt"
window_step = true
```

Window steps use the current focus commands and scroll direction.
Repeated inputs in the same direction are limited to one step every 180 milliseconds.
Momentum is ignored. Trackpad gestures and vertical workspace scrolling keep their existing behavior.

---

## 4. Decorations (`[decorations]`)

Visual styling for workspaces, active and inactive windows.

### Virtual Workspace indicators

Toggles display of the currently active virtual workspace in the menubar or in a brief status popup window. Both are enabled by default. `workspace_menu_status` controls only the workspace indicator; the descriptor and menu remain available.

**Example:**
```toml
[decorations]
# Both default to true
workspace_menu_status = false
workspace_popup_status = true
```

### `[decorations.minimap]`

A panel along the bottom of the screen in point mode's matrix look (a black wash edged in terminal green), with a card for each column of the current workspace's strip, showing its app's icon, and the workspace number at its left in green monospace. The focused column's card is outlined in glowing green, and the outline slides to the next card as you move, its leading edge running ahead so it stretches toward where it is going; shown again later, it starts from the column you left. The icons of columns that are off screen are dimmed. The panel glitches in and out, as point mode's grid does; under Reduce Motion it appears and disappears at once. Hovering over it keeps it up. Moving left or right along the strip (focus, swap), pinning or unpinning a window, or swiping brings it up. So does stepping up or down to another workspace (`window_virtualopen_north` / `_south` and the like), which shows the workspace you land on, the marker sliding to its focused column. Nothing else brings it up: a jump to a numbered workspace (`window_virtualnum_<number>`, the menu) takes it down at once, and resizing and centring leave it down. With the minimap on, it takes the place of the workspace number popup. It stays up while toggled on with `strip_show`.

| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `enabled` | Boolean | `false` | Show the minimap briefly while navigating. |
| `interactive` | Boolean | `true` | Clicking an icon focuses that column's window. |
| `duration` | Float (seconds) | `1.0` | How long the minimap stays up after the last navigation. |
| `style` | String | `'icons'` | `'icons'`: one icon per column, the marker around the focused one. `'layouts'`: each column a tile as wide as the column really is (a screen's width of strip is three icons wide), the focused one brighter, and the marker framing the part of the strip that is on screen, sliding as you scroll. |

**Example:**
```toml
[decorations.minimap]
enabled = true
duration = 1.5

[bindings]
strip_show = "ctrl + alt - s"
```

### `[decorations.menu]`

Basic settings for the menubar display.

| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `enabled` | Boolean | `true` | Show the blink menu bar item unless a saved menu/command choice overrides it. Set to `false` to hide the entire item, including its descriptor, workspace indicator, and menu, freeing its menu bar space. Changes apply without restarting. |
| `orientation` | String | `'default'` | Which of the menubar elements appears first, the descriptor `'default'` or the indicator `'flipped'`. |
| `colors` | [String] | `['#FFFFFF']` | An array of hex colors defining a linear gradient (left to right) coloring the menubar display. Set a solid color by including only one element. |
| `angle` | Float | `90.0` | The angle (in degrees) of the gradient. |

To hide blink from the menu bar:

```toml
[decorations.menu]
enabled = false
```

Or in `init.lua`:

```lua
blink.setup {
  decorations = { menu = { enabled = false } },
}
```

You can also hide it with `blink hidemenu`. This choice is saved across restarts and overrides `enabled`. To show the item again:

```sh
blink showmenu
```

This command shows the item in the running daemon and remembers the new choice. Lua scripts can use `blink.showmenu()` and `blink.hidemenu()`, or bind `showmenu` and `hidemenu` to keys. Choices are stored in `$XDG_STATE_HOME/blink/menu-bar.json` (normally `~/.local/state/blink/menu-bar.json`); removing this file while blink is stopped restores the configuration's behavior.

The menu lists every workspace that has windows: its number and the icon of each app in it (hover for their names), the current one checked; pick one to switch there. Below **Settings…** (see [The settings panel](#the-settings-panel)) and **Open Config File…** (which opens the configuration blink is using in your default text editor), under **Columns on** *the screen's name*, it picks the current workspace's layout on that screen, **2 Columns** or **3 Columns**: windows there are then a whole number of columns wide (a half or full with 2, a third, two thirds or full with 3), which `window_resize` steps through and auto-fill keeps to. Switching between them resizes the windows to fill the screen down to a column and leaves full-width ones. **Reset Widths** does the same for windows wider than that, full-width ones included. **Quit blink** is last.

The permission setup menu remains visible until the required macOS access is granted.

### `[decorations.menu.descriptor]`
Settings for the descriptor component of the menubar display. The descriptor component is a visual marker for the blink menubar item.
| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `style` | String | `'symbol'` | Composition of the descriptor. Options are any SF Symbol `'symbol'`, any string of text `'text'`, both of those `'both'`, or nothing `'hidden'` |
| `text` | String | `'VW'` | Text shown if `'text'` or `'both'` style is selected. |
| `symbol` | String | `'blink'` | The built-in blink mark (`'blink'`) or any SF Symbol, shown if `'symbol'` or `'both'` style is selected. SF Symbol names can be found in the [SF Symbols App](https://developer.apple.com/sf-symbols/), in the Xcode library, or in a variety of places online. |

### `[decorations.menu.indicator]`
Settings for the indicator component of the menubar display. The indicator component shows your current (and optionally all active) virtual workspace(s).

**Important Note: The `'unicode'` and `'marked'` formats only mean anything next to the workspaces they are not, so they are incompatible with the single-item `'mono'` and `'paged'` styles and will fall back to `'default'`.**

| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `style` | String | `'occupied'` | `'occupied'` shows your current workspace and every workspace with windows, each in a rounded square (filled for the current one). `'multi'` shows all virtual workspaces, `'mono'` only your current one, and `'paged'` your current workspace over how many there are (`2 / 4`). |
| `format` | String | `'default'` | The format of the character(s) which represent your virtual workspace(s).<br>Options are regular numbers `'default'`, Roman numerals `'roman'`, any pair of Unicode characters `'unicode'`, or the inactive Unicode character with the active workspace shown as its number `'marked'` (`· 2 · ·`). |
| `font_size` | Float (2.0 to 24.0) | `13.0` | Font size of the indicator in point. |
| `active_character` | Char | `'☉'` | The Unicode character which represents an active workspace in the `'unicode'` format. |
| `inactive_character` | Char | `'○'` | The Unicode character which represents an inactive workspace in the `'unicode'` format. |


### `[decorations.inactive.dim] (Native macOS Dimming)`

blink supports native macOS window dimming. To use this mode, **only** set `opacity` (and optionally `opacity_night`). Do not set a `color`.

| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `opacity` | Float (-1.0 to 1.0) | `0.0` | Dimming intensity. `-1.0` is fully black, `1.0` is fully white. |
| `opacity_night` | Float (-1.0 to 1.0) | *opacity* | Dimming intensity used when macOS is in Dark Mode. |

**Example:**
```toml
[decorations.inactive.dim]
opacity = -0.15
opacity_night = -0.25
```

---

## Point mode (`[point_mode]`)

Point and click without the mouse. Tap left ⌘ on its own and point mode turns
on, showing the grid (below), or hints with `overlay = "hints"`.

**Hints**: a small label under each clickable thing in the
focused window (buttons, links, fields, tabs, menu items, rows), read off the
window's accessibility tree, as Neru does. Type a label to jump the pointer to
its element; it lights up. Labels are made of `hint_characters` (the home row by
default), one letter each when there are few enough, two (or three) when
there are more; a key no label goes on with is ignored, and Escape backs out
of what is typed so far. A window with nothing to label (a game, a canvas)
shows the grid instead. Moving focus to another window while hints show
(⌃⌥-arrow, say) brings up that window's hints once it is in place.

**Grid** (the default): a two-letter grid, as in Mouseless. The display is cut into cells
of at least 140 × 48 points, each labelled with two letters: the first picks
its row, the second its column (`a` to `z` by default, `grid_characters`).
A 2560 × 1400 display has 26 rows of 18 columns; a 1440 × 900 laptop, 18
rows of 10. The grid is washed in turquoise, its labels white. Once the row's
letter is typed, only that row shows, the rest of the display clear.

`theme = "matrix"` draws it instead on a dark wash, in glowing terminal
green; `"matrix_rain"` adds faint code falling behind the grid. The rain
is played by Core Animation in the window server, so blink does no work
while it falls.

The second letter takes the pointer to the cell's middle and cuts the cell
like the keyboard, a spot under each key of `rows`:

```
q w e r t y u i o p
a s d f g h j k l ;
z x c v b n m , . /
```

A third key clicks the middle of its spot and ends point mode: three keys
reach anything, within about 14 × 16 points. Hold ⌘ with the third key
(either ⌘) to right-click it instead. Backspace backs out a step (from
the cell to its row, from the row to nothing typed); Escape drops all of it.

- The arrow keys move the pointer anywhere on the display. A tap moves it
  `nudge` points (10 by default). Held, it glides, gently gathering speed up
  to a cap, and stops the moment you let go. Hold two at once to glide
  diagonally.
- **Space** left-clicks where the pointer is and turns point mode off.
- **⌘-Space** (either ⌘) right-clicks where the pointer is and turns point mode
  off.
- **Escape** backs out of a label typed (or a grid cell picked); with nothing
  typed, it turns point mode off, leaving the pointer where it is. A real
  mouse click, a Space switch or a display change also turn it off. Tapping ⌘
  again leaves it on.

While point mode is on it takes every plain key (Shift aside), so nothing you
type reaches the app underneath. Keys typed with ⌘, ⌃ or ⌥ held (but ⌘ with
Space or one of the letters in `rows`) go the usual way and point mode stays on: ⌃⌥← still focuses the next window,
and a chord blink has no binding for reaches the app. A tap only counts when nothing else happens in between, so Cmd-C,
Cmd-click and Cmd-scroll never turn it on. The grid covers the display the
pointer is on when point mode starts.

Everything is optional; these are the defaults:

```toml
[point_mode]
trigger = "lcmd"          # or "rcmd", or "none" to use a binding instead
tap_timeout_ms = 300      # release within this long for it to count as a tap
rows = ["qwertyuiop", "asdfghjkl;", "zxcvbnm,./"]  # the keys point mode listens to, and a grid cell's spots
show_grid = true          # false: nothing drawn, the keys still work
dim = 0.0                 # how dark the screen goes: 0 none, 1 black
nudge = 10                # points per tapped arrow key
grid_characters = "abcdefghijklmnopqrstuvwxyz"  # the grid's labels: row letter, column letter
overlay = "grid"          # or "hints": what point mode shows
theme = "turquoise"       # the grid's look: "turquoise", "matrix" or "matrix_rain"
hint_characters = "asdfghjkl"  # the letters hint labels are made of
```

Keys are matched by the key that types them on your keyboard layout. To start
point mode with a key combination instead of a tap, set `trigger = "none"` and
bind `mouse_point` (for example `mouse_point = "cmd - semicolon"`). From Lua,
use `blink.mouse.point()`. `blink send-cmd mouse point` starts it from a
script and `blink send-cmd mouse point-off` ends it, without a click.

## 5. Keybindings (`[bindings]`)

Bindings map a key combination to an action. A binding can be a single string or an array of strings.

Format: `"[modifiers-]key"`. For example `alt + cmd - j` and `cmd - j`.

Available modifiers are:
- `alt`, `lalt`, `ralt`
- `ctrl`, `lctrl`, `rctrl`
- `cmd`, `lcmd`, `rcmd`
- `shift`, `lshift`, `rshift`
- `fn`

For a full list of parseable keys (i.e. `leftarrow`) check the source:
https://github.com/karinushka/paneru/blob/3790b01f8d65df5d9000142db7cf25f9270dcccc/src/config.rs#L1466-L1601


### Window commands

| Action | Description |
| :--- | :--- |
| `window_focus_west` / `_east` | Focus window to the left/right. From a floating window, minimizes it and goes back to the workspace's last-focused tiled window. Also minimizes every floating window lying underneath the strip. |
| `window_focus_north` / `_south` | Focus window above/below. If no window exists, switches focus to the display in that direction. |
| `window_focus_first` / `_last` | Jump to the start/end of the strip. Floating windows are minimized as with `window_focus_west` / `_east`. |
| `window_focus_managed` | Switch to a previously focused window on this workspace. |
| `window_focus_unmanaged` | Switch to a previously focused floating window on this workspace. |
| `window_swap_west` / `_east` | Swap current window with neighbor. |
| `window_swap_north` / `_south` | Swap current window above/below. If no window exists, moves the window to the display in that direction. |
| `window_swap_first` / `_last` | Move current window to start/end of strip. |
| `window_focus_<n>` | Focus the window in column `n` (1-based, e.g. `window_focus_3`). |
| `window_swap_<n>` | Move the current window to column `n` (1-based), shifting the columns in between. |
| `window_center` | Center the current window in the viewport. |
| `window_resize` | Cycle through preset widths (Grow). |
| `window_grow` | Alias for `window_resize`. |
| `window_shrink` | Cycle through preset widths (Shrink). |
| `window_vertical_resize` | Cycle a stacked window through preset heights (Grow). No-op outside a stack. |
| `window_vertical_grow` | Alias for `window_vertical_resize`. |
| `window_vertical_shrink` | Cycle a stacked window through preset heights (Shrink). |
| `window_wider` | Grow the focused column by `window_width_step` (stops at full width). |
| `window_narrower` | Shrink the focused column by `window_width_step`. |
| `window_taller` | Grow a stacked window by `window_height_step`. No-op outside a stack. |
| `window_shorter` | Shrink a stacked window by `window_height_step`. No-op outside a stack. |
| `window_fullwidth` | Toggle full-width mode. |
| `window_manage` | Toggle between tiled and floating state. |
| `window_stack` | Stack the current window into the column on the left. |
| `window_unstack` | Pull a window out of a stack into its own column. |
| `window_tabbeddisplay` | Toggle the focused stack between a normal split display and a tabbed display (one window visible at a time, sharing the full column). Cycle tabs with `window_focus_north`/`window_focus_south`. |
| `window_pin_left` | Pin the focused window to the left edge of the display, one column wide (half the display with 2 columns, a third with 3); the strip scrolls in the rest. Pressing it again unpins the window back into its column. One pin per virtual workspace; it hides and shows with its workspace. Focus reaches it by moving west off the start of the strip. Moving focus never leaves a gap beside the pin: a window wider than the space left scrolls away when others can fill the screen, and otherwise narrows until it has focus again. |
| `window_equalize` | Make all windows in a stack equal height. |
| `window_balance` | Make all columns in the strip the same width as the focused window. |
| `window_resetwidths` | Set every window in the current workspace that is wider than it should be now (full width, or several columns) back to that width (a column, or more to fill empty space), and leave the others (also in the menu bar menu as **Reset Widths**). |
| `window_columns_<count>` | Lay the current workspace out in `<count>` columns (the menu bar menu offers 2 and 3), so `window_resize` steps through whole columns up to the full width. Switching to a different count resets the windows a column wide to one column of it, leaving full-width windows as they are. |
| `window_nextdisplay` | Move focused window to the next monitor and follow it. |
| `window_nextdisplaysend` | Move focused window to the next monitor but stay on current. |
| `mouse_nextdisplay` | Warp mouse cursor to the next monitor. |
| `mouse_point` | Start [point mode](#point-mode-point_mode). |
| `window_snap` | Snap an overflowing window into the viewport. |
| `window_raise_floating` | Make the floating windows layer visible on the current workspace. |
| `window_togglefloatlayer` | Selectively move the floating windows in front or behind of the workspace windows. |
| `window_copyrule` | Copy a window rule template for the focused window to the clipboard. |
| `showmenu` | Show the blink menu bar item and remember the choice across restarts. |
| `hidemenu` | Hide the entire blink menu bar item and remember the choice across restarts. |
| `strip_show` | Show the [strip minimap](#decorationsminimap) until pressed again. Works whether or not `[decorations.minimap] enabled` is set. |
| `quit` | Exit blink. |
| `restart` | Restart the blink service (`blink restart`). |

**Example:**
```toml
[bindings]
window_focus_west = "cmd - h"
window_resize = ["alt - r", "ctrl - r"]
```

### Virtual workspaces (Experimental)

blink allows having virtual spaces inside of the native macOS workspace.
Logically it can be thought of several strips of windows (rows) stacked on top
of each other within the single workspace. Similar to how Niri implements the
movement between the vertical workspaces.

Shifting up or down goes to the previous or next strip of windows - wrapping
around at the start or the end.

Moving the last window out of the virtual row, will "collapse it".

With more than one display, the workspaces of every display share one numbering, so the keyboard reaches them all: displays in their arrangement, left to right (then top to bottom), and each display's workspaces in order. With a monitor on the left holding two workspaces and the laptop on the right holding one, they are 1, 2 and 3. `window_virtualnum_<number>` switches to that workspace on whichever display it is, moving focus there; `window_virtualmovenum_<number>` / `window_virtualsendnum_<number>` move the focused window there, across displays if need be; `window_virtualopen_north` / `_south` step through them all. A number past the last opens a new workspace on the display in front. Adding a workspace shifts the numbers of those after it. The menu bar and the minimap show the same numbers.

Virtual workspaces can also be navigated using trackpad gestures. If `[swipe.gesture]` is configured, a vertical 3/4-finger swipe will switch between virtual workspace rows, while horizontal swipes continue to scroll the strip as usual. For mouse users, see the `vertical_modifier` option under `[swipe.scroll]`.

| Action | Description |
| :--- | :--- |
| `window_virtual_north` / `_south` / `_first` / `_last` | Switch to the previous/next or first/last virtual workspace (row of windows), unconditionally. `_east` or `_west` are aliases for `_north` and `_south`. |
| `window_virtualfocus_north` / `_south` | Like `window_virtual_north`/`_south`, but if the focused window is in a stack and has a neighbor above/below, focuses that neighbor instead of switching — the same within-column traversal as `window_focus_north`/`_south`. Only switches the virtual workspace once there's nothing left to focus that way. No `_east`/`_west`/`_first`/`_last` form (there's no "focus" reading to pair with those). |
| `window_virtualopen_north` / `_south` | Switch to the previous/next virtual workspace that has windows, skipping empty ones and wrapping around past the first or last. Never creates a workspace; with only one that has windows, it does nothing. |
| `window_virtualnum_<number>` | Switch directly to the numbered virtual workspace. |
| `window_virtualmove_north` / `_south` / `_first` / `_last` | Move currently focused window to the previous/next or first/last virtual workspace and follow it. `_east` or `_west` are aliases for `_north` and `_south`. |
| `window_virtualsend_north` / `_south` / `_first` / `_last` | Move currently focused window to the previous/next or first/last virtual workspace but stay on the current one. `_east` or `_west` are aliases for `_north` and `_south`. |
| `window_virtualmovenum_<number>` | Move currently focused window to the numbered virtual workspace and follow it. |
| `window_virtualsendnum_<number>` | Move currently focused window to the numbered virtual workspace but stay on the current one. |


**Example:**
```toml
[bindings]
window_virtual_north = "cmd + shift - k"
window_virtual_south = "cmd + shift - j"
window_virtualmove_north = "cmd + alt - k"
window_virtualmove_south = "cmd + alt - j"
window_virtualnum_1 = "cmd + alt - 1"
window_virtualnum_2 = "cmd + alt - 2"
window_virtualnum_3 = "cmd + alt - 3"
window_virtualmovenum_1 = "cmd + alt + ctrl - 1"
window_virtualmovenum_2 = "cmd + alt + ctrl - 2"
window_virtualmovenum_3 = "cmd + alt + ctrl - 3"
window_virtualsendnum_1 = "cmd + alt + shift - 1"
window_virtualsendnum_2 = "cmd + alt + shift - 2"
window_virtualsendnum_3 = "cmd + alt + shift - 3"
```

**Example command line:**
```shell
# Move to the previous virtual workspace.
$ blink send-cmd window virtual north
# Move the current window to the next virtual workspace.
$ blink send-cmd window virtualmove south
# Move directly to virtual workspace 3.
$ blink send-cmd window virtualnum 3
# Move the current window to virtual workspace 3 and follow it.
$ blink send-cmd window virtualmovenum 3
# Send the current window to virtual workspace 3 and stay here.
$ blink send-cmd window virtualsendnum 3
```

See [QUERY_AND_SUBSCRIBE_FORMAT.md](QUERY_AND_SUBSCRIBE_FORMAT.md) for the
structured `blink query` responses and `blink subscribe` event stream.

---

## 6. Window Rules (`[windows]`)

Define specific behaviors for applications based on their Title, Bundle ID, or
accessibility role/subrole.

| Option | Type | Description |
| :--- | :--- | :--- |
| `title` | Regex | **(Required)** Regex pattern to match the window title. |
| `bundle_id` | String | Optional Bundle ID to match (e.g., `com.apple.Terminal`). |
| `role` | String | Optional accessibility role to match exactly (e.g., `AXWindow`). A rule with `role` never matches a window that reports none. |
| `subrole` | String | Optional accessibility subrole to match exactly (e.g., `AXStandardWindow`, `AXDialog`, `AXFloatingWindow`). A rule with `subrole` never matches a window that reports none. |
| `fullscreenable` | Boolean | Optional match on whether the window has an enabled full-screen (green) title-bar button. `false` catches progress, info and other utility windows (e.g. Finder's copy window) that report `AXStandardWindow` like any main window. A rule with `fullscreenable` never matches a window whose button can't be read. |
| `floating` | Boolean | Force the window to be floating/unmanaged. |
| `manage` | Boolean | Force blink to manage this app/window even if macOS reports the app as unobservable or the window has a non-standard role/subrole. |
| `index` | Integer | Preferred position in the strip when spawned. |
| `dont_focus` | Boolean | Prevent the window from taking focus when spawned. |
| `width` | Positive Float or `"complement_focused"` | Initial width ratio for the window. Values above `1.0` create an oversized, horizontally scrollable window. `"complement_focused"` uses `1.0` minus the focused window's width ratio; if there is no focused window or it is at least 95% wide, the new window starts at full width. |
| `grid` | String | placement for floating windows: `"cols:rows:x:y:w:h"`. |
| `horizontal_padding` | Integer | Gaps to the left/right of this window. |
| `vertical_padding` | Integer | Gaps to the top/bottom of this window. |
| `bindings_passthrough`| Array (String)| Keys that should bypass blink and go directly to the app. |

For example, use `width = "complement_focused"` in a window rule to give each
new window the width remaining beside the currently focused window. A new
window opened from a full-width window also starts at full width. This width
is chosen during initial placement, before the `window_spawned` Lua hook runs.

**Example:**
```toml
[windows.terminal]
title = ".*"
bundle_id = "com.apple.Terminal"
horizontal_padding = 5
bindings_passthrough = ["ctrl-h", "ctrl-l"]
```

Windows whose subrole isn't `AXStandardWindow` or `AXFloatingWindow` (e.g.
`AXDialog`) are ignored by blink unless a rule with `manage = true` matches
them, so a `role`/`subrole` rule for such windows only takes effect for apps that
are also force-managed.

**Example:**
```toml
[windows.xcode]
title = ".*"
bundle_id = "com.apple.dt.Xcode"
manage = true

[windows.dialogs]
title = ".*"
subrole = "AXDialog"
floating = true

[windows.floating_window]
title = ".*"
subrole = "AXFloatingWindow"
floating = true
```

To keep small utility windows out of the strip in every app, without matching
titles, float the ones that have no working full-screen button. Run
`blink send-cmd printstate` to see each window's `fullscreenable` value.

```toml
[windows.utility]
title = ".*"
fullscreenable = false
floating = true
```

### Copying a window rule

Neither the bundle ID nor the exact window title is visible anywhere in the UI,
so blink can write the rule for you. Trigger it via a keybinding (e.g.,
`window_copyrule = "ctrl + alt - c"`) or run it from the command line (`blink window copyrule`). It puts a rule for the currently focused
window on the clipboard, ready to paste:

```toml
[windows.ghostty]
bundle_id = "com.mitchellh.ghostty"
title = "^blink — zsh$"
# title = ".*"   # all windows of this app
# role = "AXWindow"
# subrole = "AXStandardWindow"
# app: Ghostty  role: AXWindow  subrole: AXStandardWindow
# floating = true
# manage = true
# width = 0.5
```

The two matchers are live; everything else is a comment for you to uncomment.
`title` is anchored and regex-escaped so it matches only this window — swap in
the commented `.*` to cover every window of the app instead. The `app`, `role`
and `subrole` line is there to tell one pasted rule from the next. `role` and
`subrole` are also offered as commented-out matchers above it (omitted when the
window doesn't report one); uncomment them to target, say, only an app's
dialogs (with `manage = true`, see above). When an `init.lua` is in charge, the
snippet is written as a Lua table instead of TOML.

### Forcing management of LSUIElement or non-standard windows

Some applications (e.g., BetterTouchTool, ProtonVPN) are flagged as background apps
(`LSUIElement`) or expose windows with unusual accessibility roles such as `AXTable`
or `AXTextField`. blink normally ignores these processes and windows. Use `manage = true`
to opt in and forcibly manage the matching windows.

```toml
[windows.btt_main]
bundle_id = "com.hegenberg.BetterTouchTool"
title = "BetterTouchTool"
manage = true

[windows.btt_screenshot]
bundle_id = "com.hegenberg.BetterTouchTool"
title = "Screenshot.*"
floating = true
```

### Relaunched apps

Separately from session restore, blink remembers where each app's tiled windows
are, by app, once they have stayed put for 10 seconds. If an app quits and is
started again within 30 seconds (an update, a crash, a restart), the windows it
opens in the next minute go back to the workspaces and columns they were in:
one that lived on the current workspace lands in its old column, and one that
lived on another workspace goes back there out of sight, leaving focus where it
is. An app you open later opens where you are, as usual. A `[windows]` rule's
`index` still wins. Nothing is written to disk.

### Recreated windows

Some apps close a window and straight away open a new one in the same spot
when they change state. blink keeps a closed window's column for a second: a new
window of the same app opening within 8 points of where the old one was goes
back into that column, as wide as the old one was, instead of opening beside
the focused window. Only a window alone in its column leaves one to take back.

### Arrangement journal

Every few seconds blink checks where windows really are against where it put
them, and writes down each disagreement that lasts: a window of a hidden
workspace in view (`parked-visible`), a window on screen that is not where blink
put it (`misplaced`), or a managed window in no workspace (`stranded`). It
writes when one starts and when it ends, to
`$XDG_STATE_HOME/blink/journal.jsonl` (normally
`~/.local/state/blink/journal.jsonl`), as JSON lines carrying the app's bundle
identifier, never a window title. The file is rotated at 4 MB.

`blink doctor [hours]` sums up the last 24 hours (or `hours`): how often each
kind happened, for how long, and to which apps.

### Session Restore

blink saves its managed window layout and can restore it the next time it
starts. Restore is a startup-only phase: blink loads the saved session, applies
it after initial window discovery, keeps matching open for a short grace period,
then stops consulting the saved state until the next blink process start.

The saved session includes:

- native workspace ids
- virtual workspace rows and the selected row per native workspace
- layout structure: singles, stacks, tabs, and fullscreen strips
- display/screen association
- window identity for matching across restarts

Matched startup windows use the saved session before static `[windows]` rules.
That means saved layout, virtual workspace, display, and managed/floating state
win over configured `index`, `floating`, `width`, and `grid` rules during
restore. Unmatched startup windows, and all windows created after the restore
grace period ends, keep normal `[windows]` behavior.

| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `enabled` | Boolean | `true` | Enables session restore on startup. |
| `startup_grace_ms` | Integer (ms) | `2000` | How long blink keeps restore matching active after startup. This gives apps a chance to create windows shortly after blink starts. |
| `missing_windows` | String | `"ignore"` | Behavior when a saved window is not present during restore. Currently only `"ignore"` is supported, which drops the missing window and compacts the restored layout. |

**Example:**
```toml
[restore]
enabled = true
startup_grace_ms = 2000
missing_windows = "ignore"
```

Restore matches windows first by stable startup identity:

- window id
- process id
- bundle id

If an application has restarted and those ids changed, blink can use a
conservative fallback match:

- bundle id
- non-empty window title
- window identifier
- accessibility role
- accessibility subrole

Fallback matching is only used when it is unambiguous. If multiple current
windows could match the same saved window, blink skips that saved window rather
than moving the wrong one.

If a saved app or window is missing, the default `"ignore"` policy simply drops
it from the restored layout. Empty stacks, tab groups, columns, and virtual rows
are removed. If the previously selected virtual row is removed because all of
its windows are missing, blink selects the nearest remaining restored row for
that native workspace. If no restored row remains, the normal startup workspace
selection is kept.

For screens, blink prefers the current macOS workspace-to-display mapping when
the workspace is already present on a display. Otherwise it restores to the
saved display id when that screen is still connected, then falls back to the
current active display, then the first available display by id. blink does not
create placeholder displays or off-screen state for disconnected monitors.

---

## 7. Experimental Features

> [!WARNING]
> These features rely on undocumented macOS window-server APIs and have known issues. For example, overlay windows (like YouTube Picture-in-Picture) may be partially shaded, and layer ordering can behave unexpectedly. Both features are **disabled by default**. 
>
> Disabling **System Integrity Protection (SIP)** is **not required**, but without it blink has limited control over window layering, which is the root cause of most visual edge-cases. Enable these only if you are comfortable with occasional glitches.

### Inactive Window Overlay Dimming
Another dimming option that draws a translucent overlay on every inactive window to visually emphasize the focused one. 

**Activation:** This mode is enabled by setting **both** `opacity` and `color` under `[decorations.inactive.dim]`. In this mode, `opacity` ranges from `0.0` to `1.0`.

| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `opacity` | Float (0.0 to 1.0) | `0.0` | Opacity of the dim overlay. `0.0` is transparent, `1.0` is opaque. |
| `color` | String (Hex) | `"#000000"` | Hex color for the dim overlay (default: black). |

**Example:**
```toml
[decorations.inactive.dim]
opacity = 0.3
color = "#000000"
```

### Active Window Border
Draws a colored border around the currently focused window, and a matching orange one around a pinned window while another window has focus. A floating window never gets one, nor does a window that fills the screen (native fullscreen, `window_fullwidth`, toggled to full width, or alone on its workspace).

| Option | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `enabled` | Boolean | `false` | Enable the active window border. |
| `color` | String (Hex) | `"#FFFFFF"` | Hex color for the active window border. |
| `color_night` | String (Hex) | *color* | Hex color for the active window border when macOS is in Dark Mode. |
| `opacity` | Float (0.0–1.0) | `1.0` | Opacity of the active window border. |
| `width` | Float (px) | `2.0` | Width of the border in pixels. |
| `radius` | Number/String | `"auto"` | Corner radius in pixels or `"auto"` to match system. |

**Example:**
```toml
[decorations.active.border]
enabled = true
color = "#89b4fa"
color_night = "#cba6f7"
width = 2.0
radius = 12.0
```

In Dark Mode, the border uses `color_night`.
If `color_night` is not set, the border uses `color`, then the legacy `border_color` option, then white.
In Light Mode, the border ignores `color_night`.
The border changes color immediately when the macOS appearance changes.

> **Tip:** You can override the `border_radius` for specific applications in the `[windows]` section. See [Window Rules](#6-window-rules).

## 8. Lua Scripting

blink embeds a Lua runtime that allows full configuration via `init.lua`, replacing `blink.toml` entirely. When a Lua configuration or script exists (`$BLINK_LUA`, `$HOME/.blink.lua`, or `$XDG_CONFIG_HOME/blink/init.lua`), it takes over completely and no TOML config is read.

All options, padding, gesture settings, window rules, and keybindings documented in sections 1–7 above are available under identical names via `blink.setup{...}`.

In addition to static configuration, Lua scripting allows:
- **Event Hooks (`blink.on`)**: React to window creation (`window_spawned`), focus changes, or space switches with optional filter specs or regex matchers.
- **Keybinding Callbacks (`blink.bind`)**: Map hotkeys to custom Lua callbacks or commands.
- **State Queries (`blink.query_*`)**: Read real-time window, workspace, and display layout state without round-trip shell executions.
- **Persistent State (`blink.state`)**: Store and mutate data across reloads and daemon restarts.
- **Programmatic Layout Transformations (`ws`)**: Pure layout operations (`ws:focus`, `ws:swap`, `ws:float`, `ws:shift`, `ws:view`, etc.) for custom workflows like named scratchpads.

For complete documentation, event specifications, API reference, and examples, see the **[Lua Scripting Guide](./SCRIPTING.md)**.
