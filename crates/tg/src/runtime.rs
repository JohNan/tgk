//! `tg --runtime`: locates and verifies the Ladybird host without opening the terminal.

use std::io::{self, Write as _};

use crate::cli::GlobalOptions;
use crate::{Error, doctor, ladybird};

pub(crate) fn run(global: &GlobalOptions) -> Result<(), Error> {
    let host = ladybird::options(global).check().map_err(Error::Ladybird)?;
    let report = format!(
        "{}\n{}\n",
        doctor::describe(&host),
        host.location.path.display()
    );
    io::stdout()
        .lock()
        .write_all(report.as_bytes())
        .map_err(Error::Output)
}
