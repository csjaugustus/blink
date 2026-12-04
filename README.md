<div align="center">

<img src="images/blink.svg" alt="blink" width="160">

# blink

### why many monitor when one do trick

**blink put all window in one long strip, slide strip, window there in a blink, no lag**

**no second monitor, no third, max focus**

</div>

---

## why name blink

blink eye, window there. blink eye, pointer there

no wait, no animation lag, default zero animation, window just there, mouse not needed

| many monitor | blink |
|---|---|
| buy monitor, buy another, buy arm, dock, cable | one screen, strip go forever |
| turn neck to find window | window come to you |
| open window, other window shrink | open window, nothing shrink, strip grow |
| unplug laptop, layout explode | layout no care |
| need more room, buy more monitor | need more room, stack more strip, free |

## how work

window sit side by side on strip, strip go right forever

screen is little hole you look through, swipe four finger or press key, strip slide, window you want slide into hole

left right = slide in workspace, up down = switch workspace, go round and round

each workspace own strip, is like many monitor but cost zero

have laptop and monitor? each display has its own workspace numbers starting at 1; numbered shortcuts and up/down stay on the focused display

need one window always there? pin it, it hold one column at left, rest of strip slide beside it

## point mode

hand on keyboard, no want touch mouse? tap left ⌘ alone

grid: screen cut in many box, each box have two letter. first letter = row, second = column. type two letter, pointer go middle of that box, box cut like keyboard (q to p, a to ;, z to /). press one more key, click that spot (hold ⌘ with it = right click). three key, click anything. backspace = go back out. arrow key move pointer anywhere, hold arrow go faster

space = click, ⌘ space = right click, esc = done

want label on every button and link of window instead? `overlay = "hints"`, type label, pointer go there (window with no label get grid by itself)

no want see grid? `show_grid = false`, nothing drawn, keys still work

want hacker look? `theme = "matrix"` (green on dark) or `theme = "matrix_rain"` (with code falling)

## strip map

move, little map show at bottom, one icon per window

go up down, map show all workspace, one row each

## get

ready app go in [Releases](https://github.com/csjaugustus/blink/releases)

1. open DMG, drag blink into Applications
2. open blink, Mac say no because blink not notarized, go System Settings → Privacy & Security, scroll down, click **Open Anyway**
3. Mac ask for Accessibility, say yes, blink need it to move window

blink live in menu bar now, start by itself at login, new version? replace app, open again

or brew: `brew install csjaugustus/blink/blink`, then `blink install && blink start`, Mac ask for Accessibility, say yes, new version? `brew upgrade blink && blink restart`

how delete: `/Applications/blink.app/Contents/MacOS/blink uninstall`, then app to Bin

### if you nerd want tinker

```sh
git clone https://github.com/csjaugustus/blink.git
cd blink
cargo run                     # try
cargo install --path .        # keep
```

macOS ask for Accessibility, say yes (System Settings → Privacy & Security), blink need it to move window

run all time: `blink install && blink start`

## how control

hold ⌃⌥ (control + option), add ⇧ to move window, not just look

| key | do |
|---|---|
| ⌃⌥ ← → | go to next window, on floating window: put it away, back to strip |
| ⌃⌥ ↑ ↓ | go to next workspace with window in it |
| ⌃⌥⇧ ← → | move window |
| ⌥ 1–9 | go to workspace 1–9, ⇧ = take window there |
| ⌃⌥ R | next column width, up to full |
| ⌃⌥ F | fill screen |
| ⌃⌥ C | center |
| ⌃⌥ P | pin left, again = unpin |
| ⌃⌥ T | float, again = back in strip |
| ⌃⌥ Q | quit |
| ⌘ (tap alone) | point mode, see above |

can whitelist app to float, not go in strip, e.g. Telegram

want change any control or setting? open config file, not know how change? ask AI

## where from

blink is fork of [Paneru](https://github.com/karinushka/paneru), Paneru do hard part, blink add pin, snap, strip map, up-and-down strip, column, auto fill, and point mode

README talk like [caveman](https://github.com/juliusbrussee/caveman), good repo, make AI talk less too

MIT license
