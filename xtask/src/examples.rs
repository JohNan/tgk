//! `cargo xtask fetch-echarts-examples`: vendors the official Apache ECharts examples and their
//! JSON data into `assets/echarts/examples/`, and regenerates the corpus table in
//! `crates/tg/src/examples/corpus.rs`.
//!
//! Files are fetched from `apache/echarts-website`, which ships the compiled JavaScript examples
//! alongside their runtime data (`ROOT_PATH`). Each vendored script gets the Apache-2.0 header;
//! JSON data files are copied verbatim.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{Error, fetch, workspace_root, write_generated};

const TASK: &str = "fetch-echarts-examples";
const REPOSITORY: &str = "apache/echarts-website";
/// Pinned to the website deployment from 2026-09-01.
const COMMIT: &str = "566f0e7d964f169b9e5fcd508daaf360fe5c188f";
const SCRIPTS: &str = "examples/examples/js";
const SITE_ROOT: &str = "examples";

/// Curated subset of official ECharts examples covering all major series types, gradients,
/// shadows, rich text, custom paths, animations, `dataZoom`, `visualMap`, custom series, runtime
/// JSON loading, and ECharts 6 additions (matrices, chords, axis breaks). Restricted to examples
/// that only load JSON data from `ROOT_PATH` (no external CDN scripts, map bundles, or images).
pub(crate) const EXAMPLES: [&str; 43] = [
    "line-simple",
    "area-stack-gradient",
    "line-sections",
    "area-simple",
    "line-aqi",
    "bar-simple",
    "bar-y-category-stack",
    "bar-polar-stack-radial",
    "bar-animation-delay",
    "bar-race",
    "bar-breaks-simple",
    "dynamic-data2",
    "pie-simple",
    "pie-nest",
    "pie-roseType",
    "scatter-simple",
    "bubble-gradient",
    "scatter-effect",
    "candlestick-simple",
    "candlestick-sh",
    "heatmap-cartesian",
    "graph",
    "graph-force",
    "tree-basic",
    "tree-radial",
    "treemap-simple",
    "sunburst-drink",
    "sankey-energy",
    "parallel-aqi",
    "radar-aqi",
    "gauge-car",
    "gauge-progress",
    "funnel",
    "boxplot-light-velocity",
    "themeRiver-basic",
    "calendar-heatmap",
    "map-usa",
    "custom-profit",
    "custom-error-bar",
    "matrix-correlation-heatmap",
    "chord-simple",
    "pictorialBar-vehicle",
    "dataset-encode0",
];

const DIRECTORY: &str = "assets/echarts/examples";
const README: &str = "README.md";
const TABLE: &str = "crates/tg/src/examples/corpus.rs";
/// Relative path from `TABLE` back to the workspace root for `include_str!`.
const TABLE_TO_ROOT: &str = "../../../../";

const HEADER: &str = "/*
 * Licensed to the Apache Software Foundation (ASF) under one
 * or more contributor license agreements.  See the NOTICE file
 * distributed with this work for additional information
 * regarding copyright ownership.  The ASF licenses this file
 * to you under the Apache License, Version 2.0 (the
 * \"License\"); you may not use this file except in compliance
 * with the License.  You may obtain a copy of the License at
 *
 *   http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing,
 * software distributed under the License is distributed on an
 * \"AS IS\" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
 * KIND, either express or implied.  See the License for the
 * specific language governing permissions and limitations
 * under the License.
 */
";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Fetched {
    name: &'static str,
    title: String,
    data: Vec<String>,
}

pub(crate) fn run(check: bool) -> Result<(), Error> {
    let mut files = BTreeMap::new();
    let mut fetched = Vec::with_capacity(EXAMPLES.len());
    for name in EXAMPLES {
        let url = raw_url(&format!("{SCRIPTS}/{name}.js"));
        let script = text(fetch::download(&url, &format!("example {name}"))?, &url)?;
        let example = parse(name, &script).map_err(|problem| {
            Error::Examples(format!("cannot vendor example {name}: {problem}"))
        })?;
        files.insert(format!("{name}.js"), script_file(name, &script));
        for path in &example.data {
            if let Entry::Vacant(entry) = files.entry(data_file(path)) {
                let url = raw_url(&format!("{SITE_ROOT}{path}"));
                entry.insert(text(
                    fetch::download(&url, &format!("data file {path}"))?,
                    &url,
                )?);
            }
        }
        fetched.push(example);
    }
    let table = fetch::rustfmt(&table(&fetched), "the examples corpus table")?;
    let directory = workspace_root().join(DIRECTORY);
    for file in stale_files(&directory, &files)? {
        if check {
            return Err(Error::Stale {
                path: PathBuf::from(format!("{DIRECTORY}/{file}")),
                task: TASK,
            });
        }
        let path = directory.join(&file);
        fs::remove_file(&path).map_err(|source| Error::Io {
            action: format!("remove {}", path.display()),
            source,
        })?;
        eprintln!("removed {DIRECTORY}/{file}");
    }
    for (file, text) in &files {
        write_generated(&format!("{DIRECTORY}/{file}"), text.as_bytes(), check, TASK)?;
    }
    write_generated(TABLE, table.as_bytes(), check, TASK)
}

fn raw_url(path: &str) -> String {
    format!("https://raw.githubusercontent.com/{REPOSITORY}/{COMMIT}/{path}")
}

fn text(bytes: Vec<u8>, url: &str) -> Result<String, Error> {
    String::from_utf8(bytes).map_err(|_| Error::Examples(format!("{url} is not valid UTF-8")))
}

fn parse(name: &'static str, script: &str) -> Result<Fetched, String> {
    let title =
        front_matter(script, "title").ok_or("missing title in leading comment front matter")?;
    for (needle, what) in [
        ("CDN_PATH", "loads assets from a CDN"),
        ("$.getScript", "loads an external script"),
        ("fetch(", "uses fetch()"),
    ] {
        if script.contains(needle) {
            return Err(format!("script {what}"));
        }
    }
    let data = data_paths(script)?;
    let json = |path: &&String| Path::new(path).extension().is_some_and(|ext| ext == "json");
    if let Some(path) = data.iter().find(|path| !json(path)) {
        return Err(format!("loads non-JSON asset {path}"));
    }
    Ok(Fetched {
        name,
        title: title.to_owned(),
        data,
    })
}

fn front_matter<'a>(script: &'a str, key: &str) -> Option<&'a str> {
    let comment = script.trim_start().strip_prefix("/*")?;
    let (comment, _) = comment.split_once("*/")?;
    comment.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.trim() == key)
            .then(|| value.trim())
            .filter(|value| !value.is_empty())
    })
}

/// Extracts every static `ROOT_PATH + '/...'` path referenced in `script`, preserving order.
fn data_paths(script: &str) -> Result<Vec<String>, String> {
    const ROOT_PATH: &str = "ROOT_PATH";
    let mut paths = Vec::new();
    let mut rest = script;
    while let Some(at) = rest.find(ROOT_PATH) {
        rest = &rest[at + ROOT_PATH.len()..];
        let path = rest
            .trim_start()
            .strip_prefix('+')
            .map(str::trim_start)
            .and_then(|literal| {
                let quote = literal.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
                let (path, after) = literal[1..].split_once(quote)?;
                // Reject paths concatenated with further runtime expressions.
                (!after.trim_start().starts_with('+') && path.starts_with('/')).then_some(path)
            })
            .ok_or_else(|| {
                let context: String = rest.chars().take(40).collect();
                format!("constructs a dynamic data path: ROOT_PATH{context}")
            })?;
        if !paths.iter().any(|known| known == path) {
            paths.push(path.to_owned());
        }
    }
    Ok(paths)
}

fn script_file(name: &str, script: &str) -> String {
    format!(
        "{HEADER}\n// The Apache ECharts example `{name}` as the examples site runs it, from\n\
         // {SCRIPTS}/{name}.js of {REPOSITORY} at commit\n\
         // {COMMIT}; unchanged below this comment.\n\n{script}"
    )
}

fn data_file(path: &str) -> String {
    path.trim_start_matches('/').to_owned()
}

fn table(examples: &[Fetched]) -> String {
    let mut source = format!(
        "//! The official Apache ECharts examples vendored in `{DIRECTORY}/`, which the\n\
         //! validation suite checks.\n\
         //!\n\
         //! Generated by `cargo xtask fetch-echarts-examples`. Do not edit.\n\
         \n\
         use super::Example;\n\
         \n\
         /// The examples, in the order the suite checks them.\n\
         pub(crate) const EXAMPLES: [Example; {}] = [\n",
        examples.len()
    );
    for example in examples {
        let _ = writeln!(
            source,
            "Example {{ name: {name:?}, title: {title:?}, \
             code: include_str!(\"{TABLE_TO_ROOT}{DIRECTORY}/{name}.js\"), data: &[",
            name = example.name,
            title = example.title,
        );
        for path in &example.data {
            let _ = writeln!(
                source,
                "({path:?}, include_str!(\"{TABLE_TO_ROOT}{DIRECTORY}/{}\")),",
                data_file(path)
            );
        }
        source.push_str("] },\n");
    }
    source.push_str("];\n");
    source
}

/// Returns files under `directory` that are no longer in `files` (ignoring `README.md`).
fn stale_files(directory: &Path, files: &BTreeMap<String, String>) -> Result<Vec<String>, Error> {
    let mut stale = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let entries = match fs::read_dir(directory.join(&relative)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(Error::Io {
                    action: format!("read {}", directory.join(&relative).display()),
                    source,
                });
            }
        };
        for entry in entries {
            let entry = entry.map_err(|source| Error::Io {
                action: format!("read {}", directory.join(&relative).display()),
                source,
            })?;
            let path = relative.join(entry.file_name());
            if entry.path().is_dir() {
                pending.push(path);
                continue;
            }
            let name = path.to_string_lossy().replace('\\', "/");
            if name != README && !files.contains_key(&name) {
                stale.push(name);
            }
        }
    }
    stale.sort();
    Ok(stale)
}
