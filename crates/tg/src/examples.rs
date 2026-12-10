//! Vendored Apache ECharts examples (official and custom series) and the harness page that runs
//! them for validation tests.

mod corpus;

use tgk::Rgba8;
use tgk::json::Json;

use crate::chart::{CHART_SCRIPTS, Drawing};
use crate::ladybird;

pub(crate) use self::corpus::EXAMPLES;

const PAGE: &str = include_str!("../../../assets/templates/example.html");

const EXAMPLE: (&str, &str) = (
    "example.js",
    include_str!("../../../assets/templates/example.js"),
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Example {
    pub(crate) name: &'static str,
    pub(crate) title: &'static str,
    pub(crate) code: &'static str,
    /// Vendored JSON datasets keyed by their path under `ROOT_PATH`.
    pub(crate) data: &'static [(&'static str, &'static str)],
}

pub(crate) const CUSTOM_SERIES_EXAMPLES: [Example; 2] = [
    Example {
        name: "custom-word-cloud",
        title: "Word Cloud",
        code: include_str!("../../../assets/echarts/custom-series/examples/word-cloud.js"),
        data: &[],
    },
    Example {
        name: "custom-liquid-fill",
        title: "Liquid Fill",
        code: include_str!("../../../assets/echarts/custom-series/examples/liquid-fill.js"),
        data: &[],
    },
];

pub(crate) fn all() -> impl Iterator<Item = &'static Example> {
    EXAMPLES.iter().chain(&CUSTOM_SERIES_EXAMPLES)
}

pub(crate) fn find(name: &str) -> Option<&'static Example> {
    all().find(|example| example.name == name)
}

impl Example {
    pub(crate) fn spec(&self, drawing: Drawing) -> Json {
        let mut spec = drawing.entries();
        spec.push(("code", Json::from(self.code)));
        spec.push((
            "data",
            Json::object(
                self.data
                    .iter()
                    .map(|&(path, json)| (path, Json::from(json))),
            ),
        ));
        Json::object(spec)
    }
}

pub(crate) fn page(background: Option<Rgba8>) -> String {
    ladybird::document(PAGE, &[&CHART_SCRIPTS[..], &[EXAMPLE]].concat(), background)
}

mod suite;
mod tests;
