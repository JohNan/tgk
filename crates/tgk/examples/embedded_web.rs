//! Embeds a live web page using Unicode placeholder text (suitable for integrating into
//! a TUI layout). Press `Ctrl+Q` to quit:
//!
//! ```sh
//! cargo run -p tgk --example embedded_web -- https://example.com
//! ```
//!
//! Uses [`LadybirdRenderer`] to render the page into a virtual placement; installing
//! [`tg`](https://github.com/terminal-graphics/tgk#installing-tg) provides the Ladybird runtime.
//! Printing the returned placeholder string displays the live web page wherever those cells appear
//! on screen.

use std::error::Error;
use std::io::Write as _;
use std::time::Duration;

use tgk::ladybird::{LadybirdOptions, LadybirdRenderer};
use tgk::{App, DisplayMode, Options, Step, SurfaceOptions};

fn main() -> Result<(), Box<dyn Error>> {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://example.com".to_owned());
    let renderer = LadybirdRenderer::new(&LadybirdOptions::new())?;
    renderer.page().navigate(&url)?;

    let mut app = App::open(Options::default())?;
    let surface = app.add_surface(
        DisplayMode::Embedded { cols: 60, rows: 15 },
        SurfaceOptions::default(),
        Some(Box::new(renderer)),
    )?;
    // Flush initial setup commands before printing the placeholder text to stdout.
    app.flush(Duration::from_secs(1))?;
    if let Some(text) = app.placeholder_text(surface) {
        let mut stdout = std::io::stdout();
        write!(stdout, "{text}\r\n")?;
        stdout.flush()?;
    }
    while !matches!(app.next(None)?, Step::Exit(_)) {}
    app.close()?;
    Ok(())
}
