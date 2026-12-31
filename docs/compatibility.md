# Terminal compatibility

This page covers the terminals tested with tgk: what works in each, how well they perform, and any known quirks. Run `tg doctor` to check your own terminal.

## Summary

| Terminal | Version tested | Features | Performance |
|---|---|---|---|
| [Ghostty](https://ghostty.org) | 1.4.0 | Full support | Excellent |
| [kitty](https://sw.kovidgoyal.net/kitty/) | 0.51.1 | Full support | Excellent |
| [iTerm2](https://iterm2.com) | 3.7.11 | Minor gaps: animated images | Excellent |
| [Rex](https://www.superlogical.com/rex/) | 1.0.2, server 1.0.1 | Full support | Fair |
| [cmux](https://cmux.com) | 0.65.2 (113) | Minor gaps: animated images | Excellent |
| [Herdr](https://herdr.dev) | 0.1.21, herdr-core 0.1.23 | Minor gaps: animated images, picture placement | Excellent |
| [kmp-terminal](https://github.com/JohNan/kmp-terminal-emulator) | 1.3.0 | Full support | Fair (inline over SSH) |

- **Features:** *Full support* means everything in the [details table](#details) works. *Minor gaps* notes the exceptions.
- **Performance:** How full-window animation runs over the fastest transport the terminal offers. *Excellent* holds 60 fps at full resolution. *Good* holds 60 fps by lowering resolution while things move. *Fair* means frames slow down or arrive unevenly during heavy motion.

## Details

| | Ghostty | kitty | iTerm2 | Rex | cmux | Herdr | kmp-terminal |
|---|---|---|---|---|---|---|---|
| Pictures and charts | ✓ | ✓ | ✓ | ✓ | ✓ | Can land too high | ✓ |
| Animated images | ✓ | ✓ | First frame only | ✓ | First frame only | First frame only | ✓ |
| Live and full-screen views | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| Mouse and keyboard | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| Over SSH | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| Shared memory | ✓ | ✓ | ✓ | Compressed by Rex | ✓ | ✗ | ✗ |
| Full-window motion | 60 fps, full resolution | 60 fps, full resolution | 60 fps, full resolution | About 50 fps, lower resolution | 60 fps, full resolution | 60 fps, full resolution | 24–33 fps over SSH, mostly full resolution |

Pictures and charts are what `tg show` and `tg chart` leave in your scrollback. Live and full-screen views include live and interactive charts, `tg web`, and `tg demo`.

Shared memory is the fastest way for tgk to pass frames to a local terminal. Without it (or over SSH), tgk sends compressed pixels inline over the terminal connection. Most terminals can update part of a picture already on screen, so tgk sends only what changed. iTerm2 and cmux can't, so scrolling and full-window motion need more bandwidth there.

## Ghostty

Tested: Ghostty 1.4.0.

Everything works. Over shared memory, every `tg bench` workload holds 60 fps at full resolution.

- **Colors:** On macOS, Ghostty treats picture pixels as Display P3 while converting text colors from sRGB, which would make pictures look more saturated than text. tgk converts its colors automatically to match.
- **Shortcuts:** Ghostty intercepts a few shortcuts that `tg web` also uses, such as ⌘[ and ⌘]. The Ctrl equivalents always work, and [Keyboard shortcuts in `tg web`](troubleshooting.md#keyboard-shortcuts-in-tg-web) shows how to pass the others through.

## kitty

Tested: kitty 0.51.1.

Everything works. Over shared memory, every `tg bench` workload holds 60 fps at full resolution.

- **SSH:** kitty decodes inline pictures more slowly than Ghostty. Scrolling and small updates still run at 60 fps over SSH, while updating an entire full-size window runs at about 40 fps.
- **Before 0.49:** Over SSH, these versions put large updates to a picture in a hidden animation frame, and 0.45 through 0.48 blend translucent updates into the pixels they should replace. tgk works around both automatically. Tested with kitty 0.45.0.
- **Shortcuts:** kitty intercepts a few shortcuts that `tg web` also uses, such as ⌘L and ⌘R. The Ctrl equivalents always work, and [Keyboard shortcuts in `tg web`](troubleshooting.md#keyboard-shortcuts-in-tg-web) shows how to pass the others through.

## iTerm2

Tested: iTerm2 3.7.11.

Locally, live and full-screen views run at 60 fps and full resolution. Three things to note in iTerm2:

- **Animated images:** iTerm2 doesn't support image animation commands, so animated images show only their first frame.
- **SSH:** iTerm2 can't update part of a picture already on screen. Over SSH, tgk overlays small changes as separate pictures and sends a full replacement when much of the view changes. In a full-size window, expect 20 to 30 fps during scrolling and full-view motion.
- **Points instead of pixels:** iTerm2 reports mouse positions in points rather than pixels, and versions before 3.7.11 report cell size in points too. tgk converts them automatically, so you don't need to do anything.

iTerm2 3.7.9 and earlier draw pictures 5 points left of aligned text, with clicks off by the same amount. Update to 3.7.10 to fix this.

## Rex

Tested: Rex 1.0.2 (2522) with Rex server 1.0.1.

Every feature works, though heavy animation is limited by how Rex processes pictures. The Rex server (which runs your terminal sessions) reads each picture tgk sends over shared memory and compresses it before forwarding it to the Rex app. This costs the server about 3 ms per megabyte, so heavy animation (several megabytes per frame, 60 times a second) starts lagging. During full-window motion, tgk lowers resolution to hold about 50 fps. Lighter updates still run at 60 fps and full resolution.

Pixels sent inline (such as over SSH) arrive already compressed, so Rex forwards them unchanged.

## cmux

Tested: cmux 0.65.2 (113). Its terminals run cmux's fork of Ghostty 1.3.

Locally, everything except animated images works at 60 fps and full resolution.

- **Full-screen views:** cmux doesn't draw images placed behind cell backgrounds, which is where tgk normally puts full-screen views. tgk detects cmux via its `CMUX_SURFACE_ID` environment variable and renders those views with Unicode placeholders instead, which cmux does draw. That variable isn't forwarded over SSH, so tgk identifies cmux there by the image commands it doesn't support.
- **Animated images:** cmux doesn't support image animation commands, so animated images show only their first frame.
- **SSH:** cmux can't update part of a picture already on screen, so over SSH tgk sends a full replacement for each update in a full-screen view.
- **Colors:** Like Ghostty, cmux treats picture pixels as Display P3, and tgk converts its colors automatically to match.

## Herdr

Tested: Herdr 0.1.21 with herdr-core 0.1.23.

- **Inline only:** Herdr accepts pixels only inline, not through shared memory or files. tgk sends only what changes, so every `tg bench` workload still holds 60 fps at full resolution.
- **Pictures can land too high:** Herdr answers some terminal queries out of order: its reply to the extended cursor position query (DECXCPR) arrives after replies to later queries. When there's blank space below the cursor (such as after `clear` or in a new tab), pictures and charts land too high, overlapping the lines above them. At the bottom of a full screen, they land where they should. Full-screen views aren't affected.
- **Animated images:** Herdr's window doesn't play image animations, so animated images show only their first frame.
- **Colors:** Unlike other libghostty-based terminals, Herdr doesn't support Display P3 color profiles and displays pictures in sRGB like its text. tgk detects Herdr via its `HC_TERMINAL_ID` environment variable and leaves colors unconverted.

## kmp-terminal

Tested: kmp-terminal 1.3.0 over SSH (via [SSH Client for Android](https://play.google.com/store/apps/details?id=com.johnan.sshclient) 1.2.3).

- **Inline only:** kmp-terminal accepts pixels inline (`t=d`), not through shared memory or local files. It supports PNG (`f=100`), partial frame edits (`a=f` with `r=1` and `X=1`), frame-to-frame copies (`a=c`), image animations (`a=a`), Unicode placeholders (`U=1`), Kitty 0.50.0 feature queries (`a=q,e=...`), transient usage hints (`N=1`), and all probed DEC modes (`1016`, `2026`, `2048`, `2031`, `2033`, `1004`, `2004`) plus the Kitty keyboard protocol.
- **Over SSH (`tg bench` at 1802×851 px):** 24.0 fps full-window motion (full resolution 94% of frames, 122 ms median RTT), 25.5 fps partial updates (full resolution, 98 ms RTT), and 32.5 fps text scrolling (95 ms RTT).
- **Colors:** Uses sRGB for both text and pictures (no Display P3 color correction needed).

## Checking your terminal

The terminals above are just the ones we've tested; other terminals may work as well. Run `tg doctor` to see what your terminal supports, and `tg bench` to test its frame rate and resolution.

## How these were tested

Every terminal was tested on an M1 MacBook Pro, in full-size windows on the built-in Retina display. Each terminal was checked with:

- `tg doctor`, to record reported graphics support, transports, and mouse and keyboard modes
- A script that sends graphics commands one at a time and records each reply
- `tg bench`, run for two seconds per workload and transport
- Screen captures of an animated image and of `tg demo` over shared memory and inline
