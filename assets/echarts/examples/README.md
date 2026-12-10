# Apache ECharts examples

43 official Apache ECharts examples and their JSON datasets, embedded into `tg`'s tests so visual regression checks run completely offline.

- **Source:** [`apache/echarts-website`](https://github.com/apache/echarts-website) (compiled JS from `examples/examples/js/` and JSON data under `data/`).
- **License:** Apache-2.0 (`../LICENSE` and `../NOTICE`). Each script includes an Apache header and origin comment; the rest of the script and all JSON files are unmodified.
- **Coverage:** Spans all major series types (line, bar, pie, scatter, candlestick, heatmap, graph, tree, treemap, sunburst, sankey, parallel, radar, gauge, funnel, boxplot, themeRiver, calendar, GeoJSON map, custom series, pictorialBar, plus ECharts 6 matrix, chord, and axis breaks) while keeping all external fetches limited to local JSON data.
- **Updating:** Run `cargo xtask fetch-echarts-examples` to refresh these files and regenerate `crates/tg/src/examples/corpus.rs` (pass `--check` to verify they're in sync).
