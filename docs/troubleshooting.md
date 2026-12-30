# Troubleshooting

Start by running `tg doctor`. It checks your terminal's graphics capabilities, verifies that the Ladybird host can start, and shows how colors are handled. Pass `--json` if you want machine-readable output for scripts or bug reports.

## Nothing is displayed

### "this terminal lacks Terminal Graphics Protocol support" (exit code 3)

tgk requires a terminal that implements the [Terminal Graphics Protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/). The following terminals are tested and supported:

- [Ghostty](https://ghostty.org)
- [kitty](https://sw.kovidgoyal.net/kitty/)
- [iTerm2](https://iterm2.com)
- [Rex](https://www.superlogical.com/rex/)
- [Herdr](https://herdr.dev)
- [cmux](https://cmux.com)

Check the `Graphics` line in `tg doctor` to see what your terminal reported.

If you're connected over SSH, it's your **local** terminal that needs to support the protocol. Note that GNU Screen does not forward graphics escape sequences.

### "tmux is blocking graphics passthrough" (exit code 3)

tmux blocks graphics sequences by default unless `allow-passthrough` is enabled:

```sh
tmux set -g allow-passthrough on                       # current tmux server
echo 'set -g allow-passthrough on' >> ~/.tmux.conf     # persist across restarts
```

Once enabled, `tg doctor` will show something like `Terminal  tmux 3.8, in kitty 0.51.1`, and `tg` will automatically render using Unicode placeholders so images scroll cleanly with your pane.

### Inside cmux

`tg doctor` identifies cmux via the `CMUX_SURFACE_ID` environment variable (`Terminal  cmux (ghostty ...)`). Because cmux doesn't draw graphics behind cell backgrounds, `tg` automatically switches to Unicode placeholders for full-screen views. Note that `CMUX_SURFACE_ID` isn't forwarded over SSH.

### Leftover images on screen

If a program crashed or was force-killed before cleaning up, run `tg clear` to remove images placed by tgk, or `tg clear --all` to clear every image on screen.

## Web pages, charts, and non-PNG images

Web rendering, charts, and non-PNG image decoding are handled by the bundled [Ladybird](https://github.com/LadybirdBrowser/ladybird) host process. You can test it directly with:

```sh
tg --runtime
```

### "no Ladybird host" (exit code 4)

- **Apps built with `tgk`, or `tg` built from source:** [Install `tg`](../README.md#installing-tg) so it is on your `PATH`. Any app using `tgk::ladybird` finds the installed `tg` runtime automatically. You can also [build the host from source](../README.md#building-from-source) and set `TGK_LADYBIRD_HOST`.
- **`tg` installed from a package:** `tg` looks for its bundled runtime at `../libexec/tgk/runtime` relative to `bin/tg`. Symlink `bin/tg` onto your `PATH` instead of moving it out of the package directory, or reinstall the package if the runtime is missing.
- **If `TGK_LADYBIRD_HOST` is set:** Check that it points to an existing host binary. A broken path fails rather than falling back to an installed `tg`.

### Protocol version mismatch

Keep `tg` and the `tgk` crates in step; the error names which side to update (update `tg` if the host is older, or the app if it was built with older `tgk` crates). If `TGK_LADYBIRD_HOST` is set, unset it to use the installed `tg` runtime, or rebuild the host with `cargo xtask host`.

## Display and color issues

### Pages look too small or too large

tgk estimates your display's pixel ratio from your terminal's cell size (shown on the `Pixel ratio` line of `tg doctor`). Override it manually with `--scale 2` (or `TGK_SCALE=2`).

### Colors look washed out or oversaturated

On macOS, Ghostty interprets terminal image pixels as Display P3 while converting text from sRGB. tgk automatically compensates for this on Ghostty/macOS. Check the `Color correction` line in `tg doctor`, or override it with `--color-correction off` or `--color-correction p3`.

### Graphics look blurry while moving, then sharpen

That's dynamic resolution doing its job! When a terminal or connection can't keep up with heavy motion, tgk temporarily lowers resolution to keep frame rates smooth, then sharpens the image as soon as motion stops. Over SSH, unchanged parts of the screen stay sharp: for example, if a video plays on a page, only the video drops in resolution.

Press `F12` in any full-screen view to toggle the performance HUD (FPS, scale, and transport). You can tune or disable this behavior with:

- `--prefer sharpness`: drop frame rate before lowering resolution
- `--dynamic-resolution off`: always render at full resolution
- `--min-scale 0.5`: set a floor on how far resolution can drop (over SSH, resolution steps down to 1/2, 1/3, or 1/4)

### Older images disappear from scrollback

Most terminals cap image memory at around 320 MB per screen and evict the oldest images once that limit is reached. tgk logs a warning if a single surface might use more than a quarter of that budget.

## Keyboard shortcuts in `tg web`

`tg web` uses standard browser shortcuts for your OS:

- **macOS:** `⌘L` (address bar), `⌘R` (reload), `⌘[` / `⌘]` (back/forward), `⌘=` / `⌘-` / `⌘0` (zoom)
- **Linux / Windows:** `Ctrl+L`, `Ctrl+R`, `Alt+←` / `Alt+→`, `Ctrl+=` / `Ctrl+-` / `Ctrl+0`

A brief hint bar below the toolbar shows the active shortcuts when a page opens. Some terminals intercept a few of these keys before `tg` ever sees them:

- **macOS Ghostty & kitty:** Ghostty intercepts `⌘[` and `⌘]` for split navigation, kitty intercepts `⌘L` and `⌘R`, and both intercept `⌘=`/`⌘-`/`⌘0` for terminal font size. Every `tg web` shortcut also works with `⌃` (`Ctrl`) instead of `⌘`, and the hint bar highlights the ones that actually reach `tg`.
  - To let Ghostty forward `⌘[` and `⌘]` when there's no split to switch to, add to your Ghostty config:
    ```
    keybind = performable:super+[=goto_split:previous
    keybind = performable:super+]=goto_split:next
    ```
  - To let kitty forward a shortcut, unmap it in `kitty.conf` (for example, `map cmd+l`).
- **Inside tmux:** `⌘` shortcuts aren't forwarded, so use the `Ctrl` equivalents.
- **Word/line navigation in Ghostty on macOS:** Ghostty maps `⌥←`/`⌥→` to `Alt+B`/`Alt+F` and `⌘←`/`⌘→` to `Ctrl+A`/`Ctrl+E`. The address bar understands those, but if you want web pages themselves to receive the raw arrow keys while editing text, unbind them in Ghostty:
  ```
  keybind = alt+arrow_left=unbind
  keybind = alt+arrow_right=unbind
  keybind = super+arrow_left=unbind
  keybind = super+arrow_right=unbind
  ```

## Slow performance over SSH

Shared memory and temp files only work locally, so over SSH tgk sends compressed image data inline. To keep things fast, it sends only what changes and moves scrolled or dragged content inside the terminal. It continuously measures your connection's throughput and lowers resolution only when motion would drop below 20 fps. High latency alone won't reduce sharpness or frame rate, because tgk keeps multiple frames in flight at once.

Two visual effects are normal:

- The first frame may start at lower resolution while tgk measures the connection.
- Photos and gradients may briefly appear with slightly reduced colors, then refine to exact colors shortly after they stop changing.

If views are still slow:

- Check the `image updates` line in `tg doctor`. Without partial edits (as in iTerm2 and cmux), tgk has to send full images whenever much of a view changes. Ghostty 1.4 and kitty need far less bandwidth.
- Cap the frame rate with `--max-fps 20`.
- Run `tg bench` to measure the frame rate and resolution your SSH session reaches.

## Logs and performance traces

```sh
tg --log /tmp/tg.log -vv web example.com   # detailed log including Ladybird output
TGK_TRACE=/tmp/trace.json tg demo          # frame-by-frame trace for Perfetto
```

When filing a bug report, please include `tg doctor --json`, a `-vv` log if relevant, and a brief note on what you expected to happen.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success |
| `1` | General error (see stderr for details) |
| `2` | Invalid command-line argument or `TGK_*` environment variable |
| `3` | Terminal doesn't support required graphics features |
| `4` | Command requires the Ladybird host, which isn't available |
| `130` | Interrupted via `Ctrl+C` |
| `128 + N` | Terminated by signal `N` |
