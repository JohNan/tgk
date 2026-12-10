//! `tg clear`: removes tgk images (or all images with `--all`) from the terminal.

use crate::Error;
use crate::cli::{Clear, GlobalOptions};
use crate::session;

pub(crate) fn run(clear: &Clear, global: &GlobalOptions) -> Result<(), Error> {
    let mut app = session::open(session::options(global, None))?;
    let cleared = app.clear_images(clear.all).map_err(Error::App);
    let closed = app.close().map_err(Error::App);
    cleared.and(closed)
}
