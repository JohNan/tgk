# Golden screenshots

Reference images used by our visual regression tests. Each image has been manually reviewed before being committed.

- `echarts/` contains screenshots of the official Apache ECharts examples bundled in `assets/echarts/examples/`. They are rendered by Ladybird in light mode on a white background at `700×524` CSS pixels (2× DPR), then downscaled to `350×262` pixels to keep the repo light. `NAME.png` uses the Canvas renderer; `NAME-svg.png` uses the SVG renderer. The test suite renders each example and compares it against these references using a perceptual diff threshold.

Run the suite with:

```sh
cargo xtask golden
```

When screenshots intentionally change (for example, after updating Ladybird or ECharts), regenerate them with:

```sh
cargo xtask golden --update
```

Review the side-by-side diff report at `target/golden/echarts/report.html` before committing any updates.
