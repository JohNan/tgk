# tgk: Terminal Graphics Kit

https://github.com/user-attachments/assets/230a0aa7-1923-4c5e-9cf0-890b65034a95

**tgk** brings real, interactive, animated graphics into your terminal, with extremely high performance: multiple WebGL surfaces stream into a terminal window at a steady 60 FPS on an M1 chip at Retina resolutions ([how it works](#how-it-works)). Display formats include:
- Web pages, including a fully interactive mode
- WebGL surfaces
- Charts, supporting all Apache ECharts types
- SVG, including ad-hoc inline generation (e.g. for coding agents)
- Images and animations: PNG, JPEG, GIF, APNG, WebP (static and animated), AVIF, JPEG XL
- Your app! See [Building with the tgk library](#building-with-the-tgk-library)

tgk displays visualizations inline alongside your command-line workflow, pairing the customizability of the terminal with rich user interfaces and full mouse and keyboard interaction.

There are two ways to use tgk:

- **Use the `tg` cli** to display images, charts, and web pages straight in your terminal ✨
- **Build with the tgk library** to add rich, full-motion graphics or embedded web views to your own terminal applications and utilities

## Supported terminals

tgk is tested and supported on:

- [Ghostty](https://ghostty.org)
- [kitty](https://sw.kovidgoyal.net/kitty/)
- [iTerm2](https://iterm2.com)
- [Rex](https://www.superlogical.com/rex/)
- [cmux](https://cmux.com)
- [Herdr](https://herdr.dev)

tgk also works over SSH, inside tmux, and in any terminal that supports the [Terminal Graphics Protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/) (also known as the Kitty graphics protocol). See [terminal compatibility notes](docs/compatibility.md).

## Installing `tg`

Prebuilt packages are available on the [Releases page](https://github.com/terminal-graphics/tgk/releases). See below for OS-specific instructions.

### macOS (Apple silicon, macOS 15 Sequoia or later)

Install via [Homebrew](https://brew.sh):

```sh
brew install --cask terminal-graphics/tap/tgk
```

Or download `tgk-VERSION-macos-arm64.zip`, unpack it, and symlink `bin/tg` into a directory on your `PATH`. (Keep `bin/tg` inside the unpacked folder so it can find its bundled runtime.) Both `tg` and the runtime are signed and notarized by Apple.

### Debian & Ubuntu (x86-64, Debian 13 / Ubuntu 24.04 or later)

```sh
sudo apt install ./tgk_VERSION-1_amd64.deb
```

### Other Linux distributions (x86-64, glibc 2.39 or later)

Download `tgk-VERSION-linux-x86_64.tar.gz`, unpack it with `tar -xzf`, and symlink `bin/tg` onto your `PATH`.

### Verify your setup

Once installed, run:

```sh
tg doctor   # check what your terminal supports
tg demo     # run an interactive demo
```

See [SECURITY](SECURITY.md#verifying-a-download) for how to verify downloads.

## Using `tg`

### Show images and web pages inline

Inline images, SVGs, or web pages directly in your scrollback:

```sh
tg show photo.png
tg show diagram.svg
tg show https://example.com
```

### Render static, live, or interactive charts

`tg chart` renders [Apache ECharts](https://echarts.apache.org/) configs from plain JSON or JavaScript files:

```sh
# Render a simple bar chart inline
echo '{"xAxis": {"type": "category", "data": ["Mon", "Tue", "Wed", "Thu", "Fri"]}, "yAxis": {"type": "value"}, "series": [{"type": "bar", "data": [120, 200, 150, 80, 70]}]}' | tg chart

# In addition to standard ECharts, tgk supports wordCloud and liquidFill
echo '{"color": ["#294D99", "#156ACF", "#1598ED", "#45BDFF"], "series": {"type": "custom", "renderItem": "liquidFill", "colorBy": "data", "data": [0.6, 0.5, 0.4, 0.3], "itemPayload": {"itemStyle": {"opacity": 0.75}}}}' | tg chart --interactive

# Render a chart from a file, matching your terminal's color theme
tg chart chart.json

# Stream updates as newline-delimited JSON to animate a live chart
./metrics-stream | tg chart --live chart.json

# Open full-screen with tooltips, hover effects, and zoom
tg chart --interactive chart.json

# Save directly to a PNG instead of drawing in the terminal
tg chart chart.json -o chart.png
```

### Browse web pages in your terminal

Open any URL or local HTML file in an interactive, full-screen browser:

```sh
tg web example.com
tg web example.com -o screenshot.png  # capture a screenshot to a PNG file
```

### Utilities

```sh
tg demo     # full-screen showcase of animated charts
tg doctor   # inspect terminal capabilities and runtimes
tg bench    # benchmark graphics throughput in your terminal
tg clear    # clear images drawn by tgk (use --all for every image)
tg serve    # JSON-lines rendering server for external apps and plugins
```

Run `tg --help` or `tg <command> --help` for the full list of options.

**SSH & tmux friendly:** Over SSH, tgk sends only what changes and moves scrolled or dragged content inside the terminal. Scrolling pages, maps, and animated dashboards stay sharp at 50 to 60 FPS on a 30 Mbit/s connection. On slower connections, tgk sends as much detail as the link can carry and sharpens the image as soon as things settle. Inside tmux (with `allow-passthrough on`), it renders through Unicode placeholders so images scroll naturally with your pane.

## Building with the tgk library

Want to render your own visualizations, dashboards, or interactive web UIs inside a terminal app? The tgk Rust crate handles the heavy lifting for you:

- Terminal ownership, capability probing, raw mode, and guaranteed cleanup on exit
- Terminal Graphics Protocol encoding, shared-memory / file / inline transports, and adaptive frame pacing
- Full keyboard, mouse, paste, and focus routing
- A text layer for drawing crisp terminal text over graphics, synced with each frame
- Pluggable renderers: render web content with `tgk::ladybird`, draw on the GPU with `tgk-wgpu`, push your own RGBA pixels, or implement `Renderer` directly

There are two recommended ways to draw:

- **Web content with Ladybird:** `tgk::ladybird` runs a browser engine in a separate process for web pages, charts, WebGL, and SVG. Build your UI with the web stack you already know.
- **GPU rendering with wgpu:** `tgk-wgpu` hands you a [wgpu](https://wgpu.rs) texture each frame, much like rendering to a window, and tgk displays it in the terminal. See [Rendering with wgpu](docs/wgpu.md).

Other renderers (CPU rasterizers or other GPU APIs) can push pixels the same way; the wgpu guide walks through the pattern.

Here's a minimal example that draws an image inline in the scrollback:

```rust
use tgk::{
    AlphaMode, App, Fit, FrameBuffer, FrameHandle, Options, PixelFormat, PixelRect, PixelSize,
};

fn main() -> Result<(), tgk::AppError> {
    let size = PixelSize::new(320, 180);
    let mut frame = FrameBuffer::new(size, PixelFormat::Rgba8, AlphaMode::Straight);
    frame.pixels_mut().fill(255);
    frame.damage_mut().set_rect(PixelRect::from_size(size));

    let mut app = App::open(Options::default())?;
    app.show_frame(FrameHandle::owned(frame).view(), Fit::Shrink, None)?;
    app.close()
}
```

Explore the bundled examples to see live pixel animation, GPU rendering, and embedded web views in action:

```sh
cargo run -p tgk --example picture          # render a custom image inline
cargo run -p tgk --example live_pixels      # animate pixels full-screen from a background thread
cargo run -p tgk-wgpu --example hello_gpu   # animate a wgpu shader with terminal text on top
cargo run -p tgk-wgpu --example mandelbrot  # render a Mandelbrot set with wgpu into scrollback
cargo run -p tgk --example embedded_web     # embed a live web page using Unicode placeholders
cargo doc -p tgk --open                     # browse the full Rust API docs
```

## How it works

tgk builds on the [Terminal Graphics Protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/), streaming rasterized pixel frames directly into your terminal emulator and routing keyboard and mouse events back to the renderer. Getting smooth 60 FPS graphics takes a carefully tuned pipeline from renderer to screen:

- **Out-of-process browser engine via a thin C++ shim:** Web pages, WebGL, charts, SVGs, and non-PNG images are rendered by [Ladybird](https://github.com/LadybirdBrowser/ladybird) inside a lightweight C++ host process (`tgk-ladybird-host`). Frames stream into tgk's Rust presentation engine through a shared-memory ring buffer, while input events and navigation travel over a compact binary socket protocol. The reference `tg` cli bundles the Ladybird runtime so everything works out of the box.
- **Vectorized pixel kernels (SIMD / NEON):** Every frame runs through fixed-width, auto-vectorized Rust kernels (compiling down to NEON on Apple silicon and SIMD on x86-64) for pixel format conversion, damage comparison, fixed-point sRGB-to-Display P3 color correction, and multi-threaded area-averaging downscaling without per-frame heap churn.
- **Tile-based presentation & adaptive resolution:** tgk diffs incoming frames against a shadow buffer to upload only what changed. Localized updates switch to a grid of cell-aligned ~256 px tiles inside synchronized terminal updates; heavy full-screen motion uses double-buffered atomic swaps and dynamic resolution scaling, sharpening right back to native 1:1 pixels once motion settles.
- **Zero-copy SHM transport with automatic fallbacks:** At startup, tgk probes the terminal and picks the fastest available path: POSIX shared memory (`shm`) locally to avoid base64 encoding overhead, falling back transparently to temp files or inline escape sequences over SSH, and Unicode placeholders inside tmux.
- **Bandwidth-aware updates over SSH:** tgk detects content that moved between frames, copies it inside the terminal, and sends only the remaining pixels as compact palette PNGs. It paces frames using measured throughput and latency so they don't queue up, and refines anything sent with reduced colors or resolution once it holds still.

## Building from source

Install [rustup](https://rustup.rs), then build and install `tg`:

```sh
cargo install --locked --path crates/tg
tg doctor
```

Showing PNG files works immediately with no extra dependencies. To render web pages, charts, or other image formats from a source build, you'll also need to build the Ladybird host:

```sh
cargo xtask ladybird   # clone and build the pinned Ladybird revision
cargo xtask host       # build tgk-ladybird-host against it
export TGK_LADYBIRD_HOST="$PWD/target/ladybird-host/tgk-ladybird-host"
```

### Shell completions (source builds)

If you built from source rather than installing a package, you can generate shell completions directly from `tg`:

```sh
# zsh (make sure ~/.zfunc is in your fpath before compinit)
tg --bpaf-complete-style-zsh > ~/.zfunc/_tg

# bash (4.2+ with bash-completion)
tg --bpaf-complete-style-bash > ~/.local/share/bash-completion/completions/tg
```

`--bpaf-complete-style-fish` is also available.

### Running checks & tests

```sh
cargo install --locked cargo-deny
cargo xtask ci
```

`cargo xtask ci` runs formatting, Clippy (including Linux cross-checks), tests, rustdoc, and `cargo-deny`. If you've built the Ladybird host, it runs the host integration tests automatically too.

## More documentation

- [Rendering with wgpu](docs/wgpu.md): draw terminal surfaces on the GPU and layer text over them
- [Terminal compatibility](docs/compatibility.md): tested terminals, versions, feature support, and performance
- [Troubleshooting](docs/troubleshooting.md): common fixes for tmux, Ghostty, kitty, SSH, and colors
- [Building the Ladybird host & runtime](docs/building-the-host.md): deep dive into host builds, Linux containers, and updating Ladybird
- [Security](SECURITY.md): reporting vulnerabilities and verifying release downloads

## License

MIT (see [LICENSE](LICENSE)). Run `tg --licenses` to view third-party licenses.
