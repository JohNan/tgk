// Live 4-chart dashboard for dashboard.html (requests/sec, regional bars, load gauge, and
// latency scatter), streaming synthetic data at 10 Hz.
//
// Accepts `{ theme, background }` from tg to match the terminal's color scheme, and
// `{ auto: true/false }` to toggle streaming (starts streaming automatically on load).
//
// SPDX-License-Identifier: MIT

(() => {
    "use strict";
    const POINTS = 120;
    const EVERY = 100;
    let theme = matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : null;
    let background = null;
    let charts = [];
    let timer = null;

    const walk = (value, step, low, high) =>
        Math.min(high, Math.max(low, value + (Math.random() - 0.5) * step));

    let time = Date.now();
    const traffic = [];
    let requests = 400;
    for (let index = 0; index < POINTS; index++) {
        requests = walk(requests, 60, 100, 900);
        traffic.push([time - (POINTS - index) * EVERY, Math.round(requests)]);
    }
    const regions = ["Europe", "Americas", "Asia", "Africa", "Oceania"];
    let shares = regions.map(() => 100 + Math.random() * 300);
    let load = 40;
    let latency = Array.from({ length: 40 }, () => [Math.random() * 100, 20 + Math.random() * 80]);

    // Skip initial entrance animations and finish each update transition just before the next tick.
    const base = () => ({
        animationDuration: 0,
        animationDurationUpdate: EVERY - 10,
        animationEasingUpdate: "linear",
        backgroundColor: background || "transparent",
    });
    const options = () => [
        {
            ...base(),
            title: { text: "Requests per second", left: 12, top: 8 },
            tooltip: { trigger: "axis" },
            grid: { left: 50, right: 20, top: 44, bottom: 30 },
            xAxis: {
                type: "time",
                min: "dataMin",
                max: "dataMax",
                splitNumber: 4,
                axisLabel: { hideOverlap: true },
            },
            yAxis: { type: "value", min: 0, max: 1000 },
            series: [{ type: "line", showSymbol: false, areaStyle: { opacity: 0.2 }, data: traffic }],
        },
        {
            ...base(),
            title: { text: "By region", left: 12, top: 8 },
            tooltip: {},
            grid: { left: 70, right: 20, top: 44, bottom: 30 },
            xAxis: { type: "value", max: 500 },
            yAxis: { type: "category", data: regions },
            series: [{ type: "bar", data: shares.map(Math.round) }],
        },
        {
            ...base(),
            series: [{
                type: "gauge",
                min: 0,
                max: 100,
                progress: { show: true },
                detail: { formatter: "{value}%", fontSize: 22 },
                title: { offsetCenter: [0, "70%"] },
                data: [{ value: Math.round(load), name: "Load" }],
            }],
        },
        {
            ...base(),
            title: { text: "Latency by size", left: 12, top: 8 },
            tooltip: {},
            grid: { left: 50, right: 40, top: 64, bottom: 30 },
            xAxis: { type: "value", name: "KiB", max: 100 },
            yAxis: { type: "value", name: "ms", max: 120 },
            series: [{ type: "scatter", symbolSize: 8, data: latency }],
        },
    ];

    const create = () => {
        for (const chart of charts) {
            chart.dispose();
        }
        const ids = ["traffic", "regions", "load", "latency"];
        charts = ids.map((id) => echarts.init(document.getElementById(id), theme));
        options().forEach((option, index) => charts[index].setOption(option));
    };

    const tick = () => {
        time += EVERY;
        requests = walk(requests, 80, 100, 900);
        traffic.push([time, Math.round(requests)]);
        traffic.shift();
        shares = shares.map((share) => walk(share, 40, 50, 480));
        load = walk(load, 8, 5, 95);
        latency = latency.map(([size, ms]) => [walk(size, 4, 0, 100), walk(ms, 6, 5, 115)]);
        const update = options();
        // Patch only series data so titles and axes stay untouched.
        update.forEach((option, index) => charts[index].setOption({ series: option.series }));
    };

    const stream = (on) => {
        clearInterval(timer);
        timer = on ? setInterval(tick, EVERY) : null;
    };

    tgk.onmessage = (message) => {
        if (!message || typeof message !== "object") {
            return;
        }
        if ("theme" in message || "background" in message) {
            if ("theme" in message) {
                theme = message.theme;
            }
            if ("background" in message) {
                background = message.background;
            }
            create();
        }
        if (message.auto !== undefined) {
            stream(message.auto === true);
        }
    };

    addEventListener("resize", () => charts.forEach((chart) => chart.resize()));
    create();
    stream(true);
    tgk.rendered();
})();
