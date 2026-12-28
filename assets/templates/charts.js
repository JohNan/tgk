// Shared ECharts initialization helpers used by chart.js and example.js. Exposes `window.tgkCharts`:
//
//   tgkCharts.init(element, { theme, renderer, background, still })
//       Initializes ECharts on `element` with theme/background defaults, dark-mode contrast tweaks
//       (palette and liquidFill container), `coordinateSystem: "none"` for wordCloud/liquidFill,
//       still-image animation disabling when `still` is true, auto-resize, and a `{ drawn: true }`
//       notification after the first rendered frame.
//
//   tgkCharts.whenDrawn(then)
//       Waits two animation frames and then invokes `then` once ECharts is idle (`finished`).
//
// SPDX-License-Identifier: MIT

(() => {
    "use strict";
    // ECharts 6 reuses the light-theme palette in dark mode, leaving slate (#505372, <2:1) and
    // purple (#785db0, <3:1) hard to read on dark terminals. Lighten those two to >4:1 contrast.
    const DARK_PALETTE = [
        "#5070dd", "#b6d634", "#9b9fbf", "#ff994d", "#0ca8df",
        "#ffd10a", "#fb628b", "#9a7fd1", "#3fbe95",
    ];

    let drawing = false;
    let afterDrawing = [];

    // Disables animations and continuous effects for static capture so ECharts' `finished` event
    // actually fires. Runs as an ECharts preprocessor so timelines and media queries are covered.
    const still = (option) => {
        option.animation = false;
        for (const series of [option.series ?? []].flat()) {
            if (series === null || typeof series !== "object") {
                continue;
            }
            series.animation = false;
            if (series.type === "graph") {
                series.force = { ...series.force, layoutAnimation: false };
            } else if (series.type === "effectScatter") {
                series.showEffectOn = "emphasis";
            } else if (series.type === "lines" && series.effect) {
                series.effect = { ...series.effect, show: false };
            }
        }
    };

    // Custom series default to cartesian axes; wordCloud and liquidFill draw directly over the
    // full viewport and fail if no xAxis/yAxis is declared.
    const wholeChart = (option) => {
        for (const series of [option.series ?? []].flat()) {
            if (
                series?.type === "custom" &&
                (series.renderItem === "wordCloud" || series.renderItem === "liquidFill") &&
                series.coordinateSystem === undefined
            ) {
                series.coordinateSystem = "none";
            }
        }
    };

    // Re-registers liquidFill in dark mode so its default container background is a subtle
    // translucent tint instead of opaque pale blue, unless the chart specifies its own color.
    const darkGlass = () => {
        const glass = "rgba(227, 247, 255, 0.12)";
        liquidFillCustomSeriesInstaller.install({
            registerCustomSeries: (name, renderItem) =>
                echarts.registerCustomSeries(name, (params, api) => {
                    const payload = params.itemPayload;
                    if (payload?.backgroundStyle?.color) {
                        return renderItem(params, api);
                    }
                    const backgroundStyle = { ...payload?.backgroundStyle, color: glass };
                    const itemPayload = { ...payload, backgroundStyle };
                    return renderItem({ ...params, itemPayload }, api);
                }),
        });
    };

    window.tgkCharts = {
        init(element, { theme, renderer, background, still: isStill }) {
            if (theme === "dark") {
                darkGlass();
            }
            let first = true;
            echarts.registerPreprocessor((option) => {
                if (first && typeof background === "string" && option.backgroundColor === undefined) {
                    option.backgroundColor = background;
                }
                if (first && theme === "dark" && option.color === undefined) {
                    option.color = DARK_PALETTE.slice();
                }
                first = false;
                wholeChart(option);
                if (isStill) {
                    still(option);
                }
            });
            const chart = echarts.init(element, theme, { renderer });
            chart.on("rendered", function firstFrame() {
                chart.off("rendered", firstFrame);
                tgk.postMessage({ drawn: true });
            });
            chart.on("rendered", () => {
                drawing = true;
            });
            chart.on("finished", () => {
                drawing = false;
                const waiting = afterDrawing;
                afterDrawing = [];
                waiting.forEach((then) => then());
            });
            addEventListener("resize", () => chart.isDisposed() || chart.resize());
            return chart;
        },

        whenDrawn(then) {
            requestAnimationFrame(() =>
                requestAnimationFrame(() => {
                    if (drawing) {
                        afterDrawing.push(then);
                    } else {
                        then();
                    }
                }),
            );
        },
    };
})();
