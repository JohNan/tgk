# Vendored Apache ECharts

`tg chart` embeds Apache ECharts directly into the `tg` binary so charts render offline and consistently across machines.

## Bundled packages

| File | Package | License |
|---|---|---|
| `echarts.min.js` | `echarts@6.1.0` (`dist/echarts.min.js`) | Apache-2.0 |
| `custom-series/word-cloud/word-cloud.auto.min.js` | `@echarts-x/custom-word-cloud@1.0.1` | Apache-2.0 + MIT (`wordcloud2.js`) |
| `custom-series/liquid-fill/liquid-fill.auto.min.js` | `@echarts-x/custom-liquid-fill@1.0.2` | Apache-2.0 |

All three bundles are unmodified copies from npm (`echarts`, `@echarts-x/custom-word-cloud`, and `@echarts-x/custom-liquid-fill`). The custom-series packages come from `apache/echarts-custom-series` and auto-register `renderItem: "wordCloud"` and `renderItem: "liquidFill"` on load.

Verify the vendored bundles against [SHA256SUMS](SHA256SUMS):

```sh
(cd assets/echarts && shasum -a 256 --check SHA256SUMS)
```

## Examples

- `examples/` contains official ECharts examples and their JSON datasets used by our visual regression tests (see [examples/README.md](examples/README.md)).
- `custom-series/examples/` contains the matching word-cloud and liquid-fill examples from `apache/echarts-custom-series`.
