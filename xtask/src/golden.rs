//! `cargo xtask golden`: runs the official ECharts visual regression suite against the reference
//! images in `tests/golden/echarts/`. With `--update`, changed or missing reference images are
//! replaced and `target/golden/echarts/report.html` shows old vs. new side by side for review.

use std::path::Path;

use crate::host::{self, Ladybird};
use crate::step::{self, Step};
use crate::{Error, workspace_root};

const UPDATE: (&str, &str) = ("TGK_GOLDEN", "update");

pub(crate) fn run(update: bool) -> Result<(), Error> {
    // Fail early if no Ladybird host is available; otherwise the suite would silently skip.
    Ladybird::locate(None)?;
    step::run_all(
        "golden",
        &steps(update, &host::developer_host()?)?,
        workspace_root(),
    )
}

fn steps(update: bool, host_path: &Path) -> Result<Vec<Step>, Error> {
    let suite = suite("ECharts golden suite", host_path)?;
    Ok(vec![
        host::build_step(),
        if update {
            suite.env(UPDATE.0, UPDATE.1)
        } else {
            suite
        },
    ])
}

pub(crate) fn suite(title: &str, host_path: &Path) -> Result<Step, Error> {
    let step = Step::cargo(
        title,
        [
            "test",
            "--locked",
            "--package",
            "tg",
            "--bin",
            "tg",
            "examples::suite",
            "--",
            "--nocapture",
        ],
    );
    host::naming(step, host_path)
}
