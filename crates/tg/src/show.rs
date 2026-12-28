//! `tg show`: displays images, SVG, HTML files, and web pages inline in the terminal.
//!
//! PNG files are sent directly to the terminal without decoding; other image formats are decoded
//! by Ladybird's sandboxed image decoder (including animations). HTML/SVG files and URLs are
//! rendered and captured via Ladybird. All inputs are validated and decoded before drawing so
//! errors don't leave partial output. With `--output`, a single source is saved as a PNG without
//! opening the terminal.

use std::ffi::OsStr;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tgk::ladybird::{CaptureOptions, DecodedImage, ImageDecoder, Wait};
use tgk::{App, Fit, FrameView, GridSize, ImageError, ImageFile};

use crate::Error;
use crate::cli::value;
use crate::cli::{GlobalOptions, Show};
use crate::ladybird::{self, Content, Pages};
use crate::session;

#[derive(Debug)]
enum Source {
    Png(ImageFile),
    Image { path: PathBuf, bytes: Vec<u8> },
    Decoded(DecodedImage),
    Page(String),
}

pub(crate) fn run(show: &Show, global: &GlobalOptions) -> Result<(), Error> {
    if show.output.is_some() {
        crate::output_takes_none(&[
            ("--rows", show.rows.is_some()),
            ("--cols", show.cols.is_some()),
            ("--fit", show.fit.is_some()),
            ("--placeholder", show.placeholder),
        ])?;
        if show.sources.len() > 1 {
            return Err(Error::Usage("--output only supports a single SOURCE"));
        }
    }
    let mut sources = show
        .sources
        .iter()
        .map(|source| classify(source, show.output.is_some()))
        .collect::<Result<Vec<_>, _>>()?;
    if let (Some(output), [source]) = (&show.output, sources.as_mut_slice()) {
        return to_file(show, global, source, output);
    }
    // Fail before starting Ladybird if stdout is redirected.
    session::require_terminal()?;
    // Start Ladybird and decode non-PNG images in parallel with terminal probing.
    let mut pages = sources
        .iter()
        .any(|source| matches!(source, Source::Page(_)))
        .then(|| Pages::new(global))
        .transpose()?;
    let (decoded, app) = std::thread::scope(|scope| {
        let decoding = scope.spawn(|| decode(global, &mut sources));
        let options = session::options(global, global.trace.clone());
        let app = session::open(options.placeholders(show.placeholder));
        (decoding.join(), app)
    });
    let decoded = decoded.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    let mut app = app?;
    let shown = decoded.and_then(|()| show_all(&mut app, show, &sources, pages.as_mut()));
    let closed = app.close().map_err(Error::App);
    shown.and(closed)
}

fn classify(source: &OsStr, decode_png: bool) -> Result<Source, Error> {
    if let Some(url) = source.to_str().and_then(ladybird::url) {
        return Ok(Source::Page(url));
    }
    let path = Path::new(source);
    let io = |source| {
        Error::Image(ImageError::Io {
            path: path.to_owned(),
            source,
        })
    };
    if ladybird::is_page(path) {
        let canonical = path.canonicalize().map_err(io)?;
        return Ok(Source::Page(ladybird::file_url(&canonical)));
    }
    if !decode_png && can_reopen(path) {
        match ImageFile::open(path) {
            Ok(image) => return Ok(Source::Png(image)),
            Err(ImageError::NotPng { .. }) => {}
            Err(error) => return Err(Error::Image(error)),
        }
    }
    let bytes = std::fs::read(path).map_err(io)?;
    Ok(Source::Image {
        path: path.to_owned(),
        bytes,
    })
}

/// Whether `path` can be reopened by `tg` and the terminal. Pipes and `/dev/fd` paths (such as
/// `tg show <(command)`) can be read only once and can't be opened by the terminal.
fn can_reopen(path: &Path) -> bool {
    let descriptor = path == Path::new("/dev/stdin")
        || ["/dev/fd", "/proc/self/fd"]
            .iter()
            .any(|directory| path.starts_with(directory));
    !descriptor && path.metadata().is_ok_and(|metadata| metadata.is_file())
}

fn decode(global: &GlobalOptions, sources: &mut [Source]) -> Result<(), Error> {
    let mut decoder = None;
    for source in sources {
        let Source::Image { path, bytes } = source else {
            continue;
        };
        let decoder = match &mut decoder {
            Some(decoder) => decoder,
            None => decoder
                .insert(ImageDecoder::new(&ladybird::options(global)).map_err(Error::Ladybird)?),
        };
        let image = decoder
            .decode(std::mem::take(bytes))
            .map_err(|error| Error::Decode {
                path: path.clone(),
                source: error,
            })?;
        *source = Source::Decoded(image);
    }
    Ok(())
}

// Default fit: natural size for full-page captures, contain for explicitly sized images, and
// shrink-to-fit otherwise.
fn fit(show: &Show, area: Option<GridSize>, page: bool) -> Fit {
    match show.fit {
        Some(value::Fit::Contain) => Fit::Contain,
        Some(value::Fit::Width) => Fit::Width,
        Some(value::Fit::Height) => Fit::Height,
        Some(value::Fit::None) => Fit::Natural,
        None if page && show.full_page => Fit::Natural,
        None if area.is_some() && !page => Fit::Contain,
        None => Fit::Shrink,
    }
}

fn capture_options(show: &Show) -> CaptureOptions {
    let wait = match &show.wait {
        None | Some(value::Wait::Load) => Wait::Load,
        Some(value::Wait::Idle) => Wait::Idle,
        Some(value::Wait::Delay(delay)) => Wait::Delay(*delay),
        Some(value::Wait::Selector(selector)) => Wait::Selector(selector.clone()),
    };
    CaptureOptions::new(wait)
        .full_page(show.full_page)
        .transparent(show.transparent)
}

fn show_all(
    app: &mut App,
    show: &Show,
    sources: &[Source],
    mut pages: Option<&mut Pages>,
) -> Result<(), Error> {
    let area = (show.rows.is_some() || show.cols.is_some()).then(|| {
        let grid = app.grid();
        GridSize::new(
            show.cols.map_or(grid.cols, NonZeroU16::get),
            show.rows
                .map_or(grid.rows.saturating_sub(1), NonZeroU16::get),
        )
    });
    for source in sources {
        match source {
            Source::Png(image) => app
                .show_image(image, fit(show, area, false), area)
                .map_err(Error::App)?,
            Source::Decoded(image) => {
                let frames: Vec<(FrameView<'_>, Duration)> = image
                    .frames()
                    .iter()
                    .map(|frame| (frame.buffer.view(), frame.duration))
                    .collect();
                app.show_animation(&frames, image.loops(), fit(show, area, false), area)
                    .map_err(Error::App)?;
            }
            Source::Page(url) => {
                let pages = pages.as_deref_mut().expect("pages should have a renderer");
                let viewport = ladybird::page_viewport(app, show.viewport, area)?;
                let picture =
                    pages.capture(app, Content::Url(url), viewport, capture_options(show))?;
                app.show_frame(picture.view(), fit(show, area, true), area)
                    .map_err(Error::App)?;
            }
            Source::Image { .. } => unreachable!("images are decoded before rendering"),
        }
    }
    Ok(())
}

fn to_file(
    show: &Show,
    global: &GlobalOptions,
    source: &mut Source,
    output: &Path,
) -> Result<(), Error> {
    if let Source::Page(url) = source {
        return ladybird::write_page(
            global,
            url,
            show.viewport,
            None,
            capture_options(show),
            output,
        );
    }
    decode(global, std::slice::from_mut(source))?;
    let Source::Decoded(image) = source else {
        unreachable!("offline image output always decodes the source");
    };
    ladybird::write_png(output, image.frames()[0].buffer.view())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_from_a_pipe_are_read_once() {
        use std::io::Write as _;
        use std::os::fd::AsRawFd as _;

        for image in [&b"\x89PNG\r\n\x1a\n and the rest of it"[..], b"a JPEG, say"] {
            let (reader, mut writer) = std::io::pipe().unwrap();
            writer.write_all(image).unwrap();
            drop(writer);
            let path = format!("/dev/fd/{}", reader.as_raw_fd());
            match classify(OsStr::new(&path), false).unwrap() {
                Source::Image { bytes, .. } => assert_eq!(bytes, image),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn pages_are_told_from_images() {
        let page = |source: &str| match classify(OsStr::new(source), false) {
            Ok(Source::Page(url)) => Some(url),
            _ => None,
        };
        for url in [
            "https://example.com",
            "HTTPS://example.com",
            "file:///x.png",
            "data:text/html,hi",
            "about:blank",
        ] {
            assert_eq!(page(url).as_deref(), Some(url));
        }
        assert_eq!(page("example.com").as_deref(), Some("https://example.com"));
        assert_eq!(
            page("localhost:8000/a.png").as_deref(),
            Some("http://localhost:8000/a.png")
        );
        for missing in [
            "photo.jpg",
            "PHOTO.JPG",
            "/tmp/a:b.png",
            "notes:draft.html",
            "/nonexistent/page.HTML",
        ] {
            let error = classify(OsStr::new(missing), false).unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with(&format!("failed to read {missing}: ")),
                "{error}"
            );
        }
    }
}
