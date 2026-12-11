# Terminal compatibility

This page covers the terminals tested with tgk: what works in each, how well they perform, and any known quirks. Run `tg doctor` to check your own terminal.

## Summary

| Terminal | Version tested | Features | Performance |
|---|---|---|---|
| [Ghostty](https://ghostty.org) | 1.4.0 | Full support | Excellent |
| [kitty](https://sw.kovidgoyal.net/kitty/) | 0.51.1 | Full support | Excellent |
| [iTerm2](https://iterm2.com) | 3.7.9 | Minor gaps: animated images, SSH, pointer offset | Excellent |
| [Rex](https://www.superlogical.com/rex/) | 1.0.0, server 1.0.1 | Full support | Fair |
| [cmux](https://cmux.com) | 0.65.2 (113) | Minor gaps: animated images, SSH | Excellent |
| [Herdr](https://herdr.dev) | 0.1.21, herdr-core 0.1.23 | Minor gaps: animated images, picture placement | Good |

- **Features:** *Full support* means everything in the [details table](#details) works. *Minor gaps* notes the exceptions.
- **Performance:** How full-window animation runs over the fastest transport the terminal offers. *Excellent* holds 60 fps at full resolution. *Good* holds 60 fps by lowering resolution while things move. *Fair* means frames slow down or arrive unevenly during heavy motion.

## Details

| | Ghostty | kitty | iTerm2 | Rex | cmux | Herdr |
|---|---|---|---|---|---|---|
| Pictures and charts | ✓ | ✓ | ✓ | ✓ | ✓ | Can land too high |
| Animated images | ✓ | ✓ | First frame only | ✓ | First frame only | First frame only |
| Live and full-screen views | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| Mouse and keyboard | ✓ | ✓ | Off by 5 points | ✓ | ✓ | ✓ |
| Over SSH | ✓ | ✓ | Still pictures only | ✓ | Still pictures only | ✓ |
| Shared memory | ✓ | ✓ | ✓ | Compressed by Rex | ✓ | ✗ |
| Full-window motion | 60 fps, full resolution | 60 fps, full resolution | 60 fps, full resolution | About 50 fps, lower resolution | 60 fps, full resolution | 60 fps, lower resolution |

Pictures and charts are what `tg show` and `tg chart` leave in your scrollback. Live and full-screen views include live and interactive charts, `tg web`, and `tg demo`.

Shared memory is the fastest way for tgk to pass frames to a local terminal. Without it (or over SSH), tgk sends compressed pixels inline over the terminal connection.

## Ghostty

Tested: Ghostty 1.4.0.

Everything works. Over shared memory, every `tg bench` workload holds 60 fps at full resolution.

- **Colors:** On macOS, Ghostty treats picture pixels as Display P3 while converting text colors from sRGB, which would make pictures look more saturated than text. tgk converts its colors automatically to match.
- **Shortcuts:** Ghostty intercepts a few shortcuts that `tg web` also uses, such as ⌘[ and ⌘]. The Ctrl equivalents always work, and [Keyboard shortcuts in `tg web`](troubleshooting.md#keyboard-shortcuts-in-tg-web) shows how to pass the others through.

## kitty

Tested: kitty 0.51.1.

Everything works. Over shared memory, every `tg bench` workload holds 60 fps at full resolution.

- **SSH:** kitty decodes inline pixels more slowly than Ghostty, so over SSH tgk lowers resolution sooner while things move or scroll.
- **Shortcuts:** kitty intercepts a few shortcuts that `tg web` also uses, such as ⌘L and ⌘R. The Ctrl equivalents always work, and [Keyboard shortcuts in `tg web`](troubleshooting.md#keyboard-shortcuts-in-tg-web) shows how to pass the others through.

## iTerm2

Tested: iTerm2 3.7.9.

Locally, live and full-screen views run at 60 fps and full resolution. Three things to note in iTerm2:

- **Animated images and SSH:** iTerm2 doesn't support image animation commands, so animated images show only their first frame. Over SSH, tgk uses those same commands to update views, so live and full-screen views freeze on the first frame. Still pictures work normally. iTerm2's development builds reply to those commands with an error, but don't support them either.
- **Pictures 5 points off:** iTerm2 3.7.9 draws pictures 5 points left of the text they line up with, which can cause minor misalignments between text and graphics. iTerm2 3.7.10 beta 3 fixes this.
- **Sizes in points:** iTerm2 reports cell size and mouse positions in points rather than pixels. tgk adjusts for both automatically, so you don't need to do anything. Development builds after 3.7.10 beta 3 report cell size in pixels ([issue 13267](https://gitlab.com/gnachman/iterm2/-/issues/13267)).

## Rex

Tested: Rex 1.0.0 (2275) with Rex server 1.0.1.

Every feature works, though heavy animation is limited by how Rex processes pictures. The Rex server (which runs your terminal sessions) reads each picture tgk sends over shared memory and compresses it before forwarding it to the Rex app. This costs the server about 3 ms per megabyte, so heavy animation (several megabytes per frame, 60 times a second) starts lagging. During full-window motion, tgk lowers resolution to hold about 50 fps. Lighter updates still run at 60 fps and full resolution.

Pixels sent inline (such as over SSH) arrive already compressed, so Rex forwards them unchanged.

## cmux

Tested: cmux 0.65.2 (113). Its terminals run cmux's fork of Ghostty 1.3.

Locally, everything except animated images works at 60 fps and full resolution.

- **Full-screen views:** cmux doesn't draw images placed behind cell backgrounds, which is where tgk normally puts full-screen views. tgk detects cmux via its `CMUX_SURFACE_ID` environment variable and renders those views with Unicode placeholders instead, which cmux does draw.
- **Animated images:** cmux doesn't support image animation commands, so animated images show only their first frame.
- **SSH:** `CMUX_SURFACE_ID` isn't forwarded to the remote machine, so tgk can't detect cmux and full-screen views don't appear. Live views freeze on their first frame because tgk updates them with image animation commands. Still pictures work.
- **Colors:** Like Ghostty, cmux treats picture pixels as Display P3, and tgk converts its colors automatically to match.

## Herdr

Tested: Herdr 0.1.21 with herdr-core 0.1.23.

- **Inline only:** Herdr accepts pixels only inline, not through shared memory or files. tgk holds 60 fps by lowering resolution while things move or scroll quickly, then sharpens the image as soon as motion stops.
- **Pictures can land too high:** Herdr answers some terminal queries out of order: its reply to the extended cursor position query (DECXCPR) arrives after replies to later queries. When there's blank space below the cursor (such as after `clear` or in a new tab), pictures and charts land too high, overlapping the lines above them. At the bottom of a full screen, they land where they should. Full-screen views aren't affected.
- **Animated images:** Herdr's window doesn't play image animations, so animated images show only their first frame.
- **Colors:** Unlike other libghostty-based terminals, Herdr doesn't support Display P3 color profiles and displays pictures in sRGB like its text. tgk detects Herdr via its `HC_TERMINAL_ID` environment variable and leaves colors unconverted.

## Checking your terminal

The terminals above are just the ones we've tested; other terminals may work as well. Run `tg doctor` to see what your terminal supports, and `tg bench` to test its frame rate and resolution.

## How these were tested

Every terminal was tested on an M1 MacBook Pro, in full-size windows on the built-in Retina display. Each terminal was checked with:

- `tg doctor`, to record reported graphics support, transports, and mouse and keyboard modes
- A script that sends graphics commands one at a time and records each reply
- `tg bench`, run for two seconds per workload and transport
- Screen captures of an animated image and of `tg demo` over shared memory and inline
