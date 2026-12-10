// Animated ECharts showcase for walkthrough.html.
// Cycles through deterministic synthetic chart scenes, morphing between scenes that share a
// `key` and cross-fading between unrelated scenes.
//
// Bridge protocol:
//   tg -> page: `{ theme, background }` initializes the chart (nothing draws before this),
//               `{ auto: true/false }` toggles auto-advance,
//               `{ scene: "next" | "previous" }` jumps immediately,
//               `{ pace: N }` speeds up timers N× (used by tests).
//   page -> tg: `{ scene: N, scenes: M }` emitted when entering 0-based scene N of M.
//
// SPDX-License-Identifier: MIT

(() => {
    "use strict";

    // Seeded mulberry32 PRNG so every run renders the same synthetic data.
    const generator = (seed) => () => {
        seed = (seed + 0x6d2b79f5) | 0;
        let mixed = Math.imul(seed ^ (seed >>> 15), 1 | seed);
        mixed = (mixed + Math.imul(mixed ^ (mixed >>> 7), 61 | mixed)) ^ mixed;
        return ((mixed ^ (mixed >>> 14)) >>> 0) / 4294967296;
    };

    // ---- Colors

    const PALETTE = [
        ["Blue", "#5070dd"], ["Lime", "#b6d634"], ["Slate", "#505372"],
        ["Orange", "#ff994d"], ["Cyan", "#0ca8df"], ["Yellow", "#ffd10a"],
        ["Pink", "#fb628b"], ["Purple", "#785db0"], ["Green", "#3fbe95"],
    ];
    const [BLUE, , , ORANGE, CYAN, , PINK, PURPLE, GREEN] = PALETTE.keys();

    const FONT =
        '"Avenir Next Condensed", "Roboto Condensed", "Helvetica Neue", "Arial Narrow", ' +
        '"Liberation Sans Narrow", "DejaVu Sans Condensed", sans-serif';

    const WHITE = [255, 255, 255];
    const BLACK = [0, 0, 0];
    const rgb = (hex) => {
        const value = parseInt(hex.slice(1, 7), 16);
        return [value >> 16, (value >> 8) & 0xff, value & 0xff];
    };
    const css = (color, opacity = 1) => `rgba(${color.map(Math.round).join(", ")}, ${opacity})`;
    const mix = (from, to, amount) =>
        from.map((value, index) => value + (to[index] - value) * amount);
    const luminance = (color) => {
        const [red, green, blue] = color.map((channel) => {
            const value = channel / 255;
            return value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
        });
        return 0.2126 * red + 0.7152 * green + 0.0722 * blue;
    };
    const contrast = (one, other) => {
        const [lighter, darker] = [luminance(one), luminance(other)].sort((a, b) => b - a);
        return (lighter + 0.05) / (darker + 0.05);
    };
    const hsl = (hue, saturation, lightness) => {
        const chroma = (1 - Math.abs(2 * lightness - 1)) * saturation;
        const channel = (offset) => {
            const at = (offset + hue * 12) % 12;
            return 255 * (lightness - (chroma / 2) * Math.max(-1, Math.min(at - 3, 9 - at, 1)));
        };
        return [channel(0), channel(8), channel(4)];
    };
    const hex = (color) =>
        `#${color.map((value) => Math.round(value).toString(16).padStart(2, "0")).join("")}`;

    // Adapts ECharts' palette and text/grid tones to maintain contrast against `background`.
    const dress = (background) => {
        const ground = rgb(background);
        const ink = contrast(WHITE, ground) >= contrast(BLACK, ground) ? WHITE : BLACK;
        const legible = (color) => {
            let amount = 0;
            while (amount < 0.8 && contrast(mix(color, ink, amount), ground) < 2) {
                amount += 0.05;
            }
            return mix(color, ink, amount);
        };
        const palette = PALETTE.map(([, color]) => legible(rgb(color)));
        const faded = (opacity) => {
            const shade = (amount) => css(mix(ground, ink, amount), opacity);
            return { text: shade(0.88), muted: shade(0.6), line: shade(0.3), faint: shade(0.11) };
        };
        return {
            background,
            ground,
            palette,
            color: (index) => css(palette[index]),
            faded,
            ...faded(1),
        };
    };

    // ---- Data and layouts

    const WIND = [
        ["N", 11], ["NE", 7], ["E", 5], ["SE", 8], ["S", 14], ["SW", 22], ["W", 30], ["NW", 19],
    ];
    const WIND_NAMES = WIND.map(([name]) => name);
    const WIND_VALUES = WIND.map(([, value]) => value);

    // Largest-remainder apportionment so integer shares sum to `count`.
    const apportion = (values, count) => {
        const total = values.reduce((sum, value) => sum + value, 0);
        const exact = values.map((value) => (value / total) * count);
        const shares = exact.map(Math.floor);
        let left = count - shares.reduce((sum, share) => sum + share, 0);
        const order = exact
            .map((value, index) => [value - Math.floor(value), index])
            .sort((a, b) => b[0] - a[0]);
        for (let at = 0; left > 0; at++, left--) {
            shares[order[at][1]] += 1;
        }
        return shares;
    };

    // Semicircular parliament seat coordinates sorted left-to-right.
    const parliament = (count, cx, cy, inner, outer) => {
        const spacing = Math.sqrt((Math.PI * (outer * outer - inner * inner)) / 2 / count);
        const rows = Math.max(1, Math.floor((outer - inner) / spacing));
        const seats = [];
        for (let row = 0; row < rows; row++) {
            const radius = inner + (row + 0.5) * ((outer - inner) / rows);
            const inRow = Math.max(1, Math.round((Math.PI * radius) / spacing));
            for (let seat = 0; seat < inRow; seat++) {
                const angle = Math.PI - (Math.PI * (seat + 0.5)) / inRow;
                seats.push([angle, cx + radius * Math.cos(angle), cy - radius * Math.sin(angle)]);
            }
        }
        seats.sort((a, b) => b[0] - a[0]);
        return { seats: seats.map(([, x, y]) => [x, y]), spacing };
    };

    // ---- Scenes
    //
    // Each scene has `{ title, key?, steps, decoration? }`:
    //   - `key`: scenes with the same key morph via ECharts universalTransition.
    //   - `steps`: `[{ option, duration, caption? }]`; step 0 replaces the chart, later steps merge.
    //   - `decoration`: `(tones) => option` for axes/labels/tracks faded in after morphing finishes
    //     and faded out before morphing to the next scene.

    const morph = (seriesKey, more) => ({ enabled: true, seriesKey, ...more });

    const windScenes = (colors) => {
        const random = generator(1);
        const data = WIND.map(([name, value], index) => ({
            name,
            value,
            groupId: name,
            itemStyle: { color: colors.color(index) },
        }));
        const rose = {
            series: [{
                id: "rose",
                type: "pie",
                roseType: "area",
                radius: ["9%", "80%"],
                startAngle: 90 + 180 / WIND.length,
                label: { show: false },
                itemStyle: { borderColor: colors.background, borderWidth: 2, borderRadius: 5 },
                animationType: "scale",
                animationEasing: "cubicOut",
                animationDuration: 900,
                animationDelay: (index) => index * 90,
                universalTransition: morph("wind"),
                data,
            }],
        };

        // Leave horizontal margin for outside labels even in narrow panes.
        const doughnut = (chart) => {
            const width = chart.getWidth();
            const outer = Math.min((Math.min(width, chart.getHeight()) / 2) * 0.76, width / 2 - 90);
            return {
                series: [{
                    id: "doughnut",
                    type: "pie",
                    radius: [outer * 0.6, outer],
                    padAngle: 1.6,
                    percentPrecision: 0,
                    itemStyle: { borderRadius: 7 },
                    animationDurationUpdate: 1000,
                    universalTransition: morph("wind"),
                    data,
                }],
            };
        };

        const labels = (tones) => ({
            series: [{
                id: "doughnut",
                label: {
                    show: true,
                    formatter: "{name|{b}}  {share|{d}%}",
                    rich: {
                        name: { color: tones.text, fontSize: 15, fontWeight: 600 },
                        share: { color: tones.muted, fontSize: 14 },
                    },
                },
                labelLine: {
                    show: true,
                    length: 12,
                    length2: 14,
                    lineStyle: { color: tones.line },
                },
            }],
        });

        const delays = WIND.map(() => random() * 500);
        const bars = {
            grid: { left: "12%", right: "12%", top: "10%", bottom: "19%" },
            xAxis: { type: "category", data: WIND_NAMES, axisTick: { show: false } },
            yAxis: { type: "value" },
            series: [{
                id: "bars",
                type: "bar",
                barWidth: "58%",
                itemStyle: { borderRadius: [6, 6, 0, 0] },
                animationDurationUpdate: 900,
                animationEasingUpdate: "circularInOut",
                universalTransition: morph("wind", { delay: (index) => delays[index] ?? 0 }),
                data,
            }],
        };
        const axes = (tones) => {
            const axisLabel = { color: tones.muted, fontSize: 14 };
            return {
                xAxis: { axisLine: { lineStyle: { color: tones.line } }, axisLabel },
                yAxis: { splitLine: { lineStyle: { color: tones.faint } }, axisLabel },
            };
        };

        const radial = {
            polar: { radius: ["14%", "80%"] },
            angleAxis: { max: Math.max(...WIND_VALUES) * 1.12, startAngle: 90, show: false },
            radiusAxis: { type: "category", data: WIND_NAMES, show: false },
            series: [{
                // Distinct id from `bars` so ECharts switches cleanly to the polar renderer.
                id: "radial",
                type: "bar",
                coordinateSystem: "polar",
                barWidth: "64%",
                // Use `borderRadius` instead of `roundCap`: roundCap paths glitch into wedges
                // during universalTransition into the parliament circles.
                itemStyle: { borderRadius: 100 },
                showBackground: true,
                animationDurationUpdate: 1000,
                universalTransition: morph("wind"),
                data,
            }],
        };
        const tracks = (tones) =>
            ({ series: [{ id: "radial", backgroundStyle: { color: tones.faint } }] });

        const seating = (width, height) => {
            const outer = Math.min(width * 0.44, height * 0.7);
            const { seats, spacing } = parliament(
                320, width / 2, height * 0.5 + outer * 0.48, outer * 0.36, outer,
            );
            let at = 0;
            const groups = apportion(WIND_VALUES, seats.length)
                .map((share) => seats.slice(at, (at += share)));
            return { groups, radius: spacing * 0.4 };
        };
        const seated = {
            series: [{
                id: "parliament",
                type: "custom",
                coordinateSystem: "none",
                animationDurationUpdate: 1000,
                universalTransition: morph("wind"),
                data,
                renderItem: (params, api) => {
                    const { groups, radius } = seating(api.getWidth(), api.getHeight());
                    return {
                        type: "group",
                        children: groups[params.dataIndex].map(([x, y]) => ({
                            type: "circle",
                            shape: { cx: x, cy: y, r: radius },
                            style: { fill: colors.color(params.dataIndex) },
                        })),
                    };
                },
            }],
        };

        const scene = (title, option, duration, decoration) =>
            ({ title, key: "wind", steps: [{ option, duration }], decoration });
        return [
            scene("Rose chart", rose, 2600),
            scene("Doughnut chart", doughnut, 3000, labels),
            scene("Bar chart", bars, 3000, axes),
            scene("Radial bar chart", radial, 2800, tracks),
            scene("Parliament chart", seated, 2600),
        ];
    };

    const pointScene = (colors) => {
        const random = generator(2);
        const COLUMNS = 56;
        const ROWS = 36;
        const groups = apportion(WIND_VALUES, COLUMNS * ROWS)
            .flatMap((share, group) => Array.from({ length: share }, () => group));
        const data = groups.map((group) => ({
            value: [random(), random(), random()],
            groupId: WIND_NAMES[group],
        }));
        const point = (index, [cx, cy], r, more) => ({
            type: "circle",
            shape: { cx, cy, r },
            style: { fill: colors.color(groups[index]) },
            ...more,
        });
        const cell = (index, width, height) => {
            const across = (width * 0.84) / COLUMNS;
            const down = (height * 0.78) / ROWS;
            return [
                [
                    width * 0.08 + ((index % COLUMNS) + 0.5) * across,
                    height * 0.08 + (Math.floor(index / COLUMNS) + 0.5) * down,
                ],
                Math.min(across, down) * 0.34,
            ];
        };
        const wave = (index, width, height) => {
            const column = index % COLUMNS;
            const row = ROWS - 1 - Math.floor(index / COLUMNS);
            const spacing = (width / COLUMNS) * 1.1;
            const scale = width / (width + row * spacing);
            const still = height * -0.5 + height * 1.28 * scale;
            const swell = spacing * 2.2 * scale;
            const rise = (time) =>
                Math.sin(column * 0.3 + time * 2.1) * Math.cos(row * 0.36 + time * 1.5);
            return {
                cx: width / 2 + (column - (COLUMNS - 1) / 2) * spacing * scale,
                cy: (time) => still - rise(time) * swell,
                r: Math.max(0.6, spacing * 0.22 * scale),
            };
        };
        const SECONDS = 6;
        const step = (series) => ({ series: [{ id: "points", ...series }] });

        const scattered = {
            series: [{
                id: "points",
                type: "custom",
                coordinateSystem: "none",
                animationThreshold: 1e5,
                animationDurationUpdate: 800,
                animationEasingUpdate: "cubicOut",
                universalTransition: morph("wind"),
                data,
                renderItem: (params, api) => {
                    const [x, y, size] = data[params.dataIndex].value;
                    return point(params.dataIndex, [x * api.getWidth(), y * api.getHeight()],
                        1.5 + size * 2.5);
                },
            }],
        };
        const waffle = step({
            animationDurationUpdate: 900,
            animationEasingUpdate: "cubicInOut",
            // Disable universalTransition so per-element `transition: ["shape"]` runs instead.
            universalTransition: { enabled: false },
            renderItem: (params, api) => {
                const [at, r] = cell(params.dataIndex, api.getWidth(), api.getHeight());
                return point(params.dataIndex, at, r, { transition: ["shape"] });
            },
        });
        const tilted = step({
            animationDurationUpdate: 1100,
            renderItem: (params, api) => {
                const { cx, cy, r } = wave(params.dataIndex, api.getWidth(), api.getHeight());
                return point(params.dataIndex, [cx, cy(0)], r, {
                    transition: ["shape"],
                    extra: { time: 0 },
                });
            },
        });
        const waving = step({
            animationDurationUpdate: SECONDS * 1000,
            animationEasingUpdate: "linear",
            renderItem: (params, api) => {
                const { cx, cy, r } = wave(params.dataIndex, api.getWidth(), api.getHeight());
                return point(params.dataIndex, [cx, cy(0)], r, {
                    transition: "extra",
                    extra: { time: SECONDS },
                    during: (during) => during.setShape("cy", cy(during.getExtra("time"))),
                });
            },
        });
        return {
            title: "Scatter plot",
            key: "wind",
            steps: [
                { option: scattered, duration: 1600 },
                { option: waffle, duration: 2200, caption: "Waffle chart" },
                { option: tilted, duration: 1200, caption: "Wave in perspective" },
                { option: waving, duration: SECONDS * 1000 },
            ],
        };
    };

    const liquidScene = (colors) => {
        const LEVELS = [0.6, 0.5, 0.4, 0.3];
        // Step levels manually per frame because liquidFill snaps to new values immediately and
        // universalTransition stops the wave animation.
        const RISE = 1500;
        const STEPS = Math.round((RISE / 1000) * 60);
        // Keep waves nearly frozen while rising, then restore normal speed once filled so they
        // don't jump in phase on the final update.
        const STILL = 1e6;
        const filled = (share) => LEVELS.map((level) => level * share);
        const glass = (chart) => {
            const size = Math.min(chart.getWidth(), chart.getHeight());
            return {
                color: LEVELS.map((_, index) => css(mix(
                    colors.palette[BLUE], colors.palette[CYAN], index / (LEVELS.length - 1),
                ))),
                series: [{
                    id: "glass",
                    type: "custom",
                    renderItem: "liquidFill",
                    coordinateSystem: "none",
                    colorBy: "data",
                    // Position the label at the final waterline so the wave splits its foreground
                    // and `labelInsideColor`.
                    label: {
                        show: true,
                        position: ["50%", `${(1 - LEVELS[0]) * 100}%`],
                        formatter: ({ value }) => `${Math.round(value * 100)}%`,
                        fontSize: size * 0.15,
                        fontWeight: 600,
                        color: colors.text,
                    },
                    itemPayload: {
                        radius: "80%",
                        center: ["50%", "47%"],
                        outline: { show: false },
                        backgroundStyle: { color: colors.faint },
                        itemStyle: { opacity: 0.8 },
                        labelInsideColor: colors.background,
                        amplitude: size * 0.025,
                        waveLength: "60%",
                        animationDuration: STILL,
                    },
                    data: filled(0),
                }],
            };
        };
        const rising = (share) => ({ series: [{ id: "glass", data: filled(share) }] });
        const rolling = { series: [{ id: "glass", itemPayload: { animationDuration: null } }] };
        const eased = (at) => 1 - (1 - at) ** 3;
        return {
            title: "Liquid fill chart",
            steps: [
                { option: glass, duration: 400 },
                ...Array.from({ length: STEPS }, (_, step) => ({
                    option: rising(eased((step + 1) / STEPS)),
                    duration: RISE / STEPS,
                })),
                { option: rolling, duration: 3200 },
            ],
        };
    };

    const wordScene = (colors) => {
        const random = generator(9);
        const WINDS = [
            ["tramontana", "boreas", "meltemi", "norther"],
            ["bora", "harmattan", "nor'easter", "bise", "gregale", "santa ana"],
            ["levante", "solano", "easterlies"],
            ["sirocco", "košava", "cape doctor"],
            ["khamsin", "ostro", "notos", "ghibli", "leveche", "southerly buster"],
            ["pampero", "libeccio", "garbino", "kona", "southwest monsoon"],
            ["zephyr", "chinook", "ponente", "zonda", "westerlies", "roaring forties"],
            ["mistral", "shamal", "cierzo", "skiron"],
        ];
        const words = WINDS
            .flatMap((names, direction) => names.map((name, index) => ({
                name,
                direction,
                weight: WIND_VALUES[direction] * (index === 0 ? 1 : 0.3 + random() * 0.5),
            })))
            .sort((a, b) => b.weight - a.weight);
        // Lay out all words from step 0 and reveal them progressively via color so positions stay
        // fixed as more words appear.
        const data = (shown) => words.map(({ name, direction, weight }, index) => ({
            value: [name, weight],
            itemStyle: { color: index < shown ? colors.color(direction) : "transparent" },
        }));
        const cloud = (chart) => {
            const width = chart.getWidth();
            const height = chart.getHeight();
            const largest = Math.min(height * 0.2, width * 0.12);
            return {
                series: [{
                    id: "cloud",
                    type: "custom",
                    renderItem: "wordCloud",
                    coordinateSystem: "none",
                    label: { fontWeight: 600 },
                    itemPayload: {
                        // Scale grid size with viewport so layout time stays constant on large panes.
                        gridSize: Math.max(4, Math.round(Math.min(width, height) / 80)),
                        sizeRange: [largest * 0.2, largest],
                        rotationRange: [0, 0],
                        shrinkToFit: true,
                        left: "4%",
                        right: "4%",
                        top: "5%",
                        bottom: "14%",
                    },
                    data: data(1),
                }],
            };
        };
        const showing = (shown) => ({ series: [{ id: "cloud", data: data(shown) }] });
        return {
            title: "Word cloud",
            steps: [
                // Hold the initial word during fade-in so layout doesn't stall the opacity transition.
                { option: cloud, duration: 400 },
                ...[2, 3, 4, 5, 6, 8, 11, 15, 20, 27, words.length].map((shown) => ({
                    option: showing(shown),
                    duration: 160,
                })),
                { option: null, duration: 2600 },
            ],
        };
    };

    const barRaceScene = (colors) => {
        const random = generator(3);
        const ROUNDS = 11;
        const RACERS = [
            [34, 3.0], [22, 4.2], [12, 3.6], [28, 2.8], [16, 4.6],
            [38, 1.6], [8, 6.4], [20, 2.2], [26, 4.0],
        ];
        const rounds = Array.from({ length: ROUNDS }, (_, round) =>
            RACERS.map(([start, pace], index) => ({
                value: Math.round(start + pace * round + (random() - 0.5) * 3),
                itemStyle: { color: colors.color(index) },
            })));
        const race = {
            grid: { left: 100, right: 80, top: "6%", bottom: "16%" },
            xAxis: { type: "value", max: "dataMax", show: false },
            yAxis: {
                type: "category",
                inverse: true,
                data: PALETTE.map(([name]) => name),
                animationDuration: 300,
                animationDurationUpdate: 300,
                axisLine: { show: false },
                axisTick: { show: false },
                axisLabel: { color: colors.text, fontSize: 16 },
            },
            series: [{
                id: "race",
                type: "bar",
                realtimeSort: true,
                barCategoryGap: "26%",
                itemStyle: { borderRadius: [0, 6, 6, 0] },
                label: {
                    show: true,
                    position: "right",
                    valueAnimation: true,
                    fontSize: 15,
                    color: colors.muted,
                },
                animationDuration: 800,
                animationEasing: "cubicOut",
                animationDurationUpdate: 800,
                animationEasingUpdate: "linear",
                data: rounds[0],
            }],
        };
        return {
            title: "Bar chart race",
            steps: [
                { option: race, duration: 1100 },
                ...rounds.slice(1).map((data) => ({
                    option: { series: [{ id: "race", data }] },
                    duration: 800,
                })),
                { option: null, duration: 1200 },
            ],
        };
    };

    const lineScene = (colors) => {
        const random = generator(4);
        const LINES = [BLUE, ORANGE, PINK, GREEN, CYAN];
        const POINTS = 48;
        const RACE = 4000;
        const values = LINES.map(() => {
            let value = 20 + random() * 30;
            const drift = (random() - 0.4) * 1.4;
            return Array.from({ length: POINTS }, () => {
                value = Math.max(4, value + drift + (random() - 0.5) * 9);
                return Math.round(value);
            });
        });
        const axisLabel = { color: colors.muted, fontSize: 14 };
        const lines = {
            grid: { left: "7%", right: 110, top: "8%", bottom: "17%" },
            xAxis: {
                type: "category",
                boundaryGap: false,
                data: Array.from({ length: POINTS }, (_, index) => index + 1),
                axisLine: { lineStyle: { color: colors.line } },
                axisTick: { show: false },
                axisLabel: { ...axisLabel, interval: 7 },
            },
            yAxis: { type: "value", splitLine: { lineStyle: { color: colors.faint } }, axisLabel },
            series: LINES.map((palette, index) => ({
                id: `line-${index}`,
                name: PALETTE[palette][0],
                type: "line",
                showSymbol: false,
                smooth: 0.3,
                color: colors.color(palette),
                lineStyle: { width: 3 },
                endLabel: {
                    show: true,
                    formatter: "{a}  {c}",
                    valueAnimation: true,
                    fontSize: 15,
                    color: colors.color(palette),
                },
                labelLayout: { moveOverlap: "shiftY" },
                animationDuration: RACE,
                animationEasing: "linear",
                data: values[index],
            })),
        };
        const stacked = {
            series: LINES.map((_, index) => ({
                id: `line-${index}`,
                stack: "all",
                smooth: 0.45,
                lineStyle: { width: 0 },
                areaStyle: { opacity: 0.92 },
                endLabel: { show: false },
                animationDurationUpdate: 1200,
            })),
        };
        return {
            title: "Line chart race",
            steps: [
                { option: lines, duration: RACE + 800 },
                { option: stacked, duration: 2600, caption: "Stacked area chart" },
            ],
        };
    };

    const calendarScene = (colors) => {
        const random = generator(5);
        const YEAR = 2025;
        const days = [];
        for (let time = Date.UTC(YEAR, 0, 1); new Date(time).getUTCFullYear() === YEAR;
            time += 86400000) {
            const day = new Date(time);
            const season = 0.5 + 0.35 * Math.sin((days.length / 365) * Math.PI * 4 - 1.2);
            const weekday = [0, 6].includes(day.getUTCDay()) ? 0.35 : 1;
            const value = Math.min(1, season * weekday * (0.55 + random() * 0.8));
            days.push([day.toISOString().slice(0, 10), Math.round(value * 100) / 100]);
        }
        // Split the year into two stacked 6-month rows so cells stay legible.
        const halves = [days.slice(0, 181), days.slice(181)];
        const busy = (value) =>
            css(mix(colors.ground, colors.palette[GREEN], 0.12 + 0.88 * value));
        const label = { color: colors.muted };
        const calendars = (width, height) => {
            const size = Math.min((width * 0.86) / 27, (height * 0.66) / 15);
            return halves.map((half, index) => ({
                left: "center",
                top: height * 0.08 + index * size * 8.4,
                cellSize: [size, size],
                range: [half[0][0], half.at(-1)[0]],
                splitLine: { show: false },
                itemStyle: { color: "transparent", borderWidth: 0 },
                yearLabel: { show: false },
                dayLabel: { ...label, firstDay: 1, fontSize: 11, nameMap: "en" },
                monthLabel: { ...label, fontSize: 13 },
            }));
        };
        // Render days as rounded rects so tiles morph smoothly into circles (`r = side / 2`).
        const day = (shape) => (params, api) => {
            const [x, y] = api.coord(api.value(0));
            const { side, corner, fill } = shape(params.coordSys.cellWidth, api.value(1));
            return {
                type: "rect",
                x,
                y,
                shape: { x: -side / 2, y: -side / 2, width: side, height: side, r: corner },
                style: { fill },
                transition: ["shape", "style"],
                enterFrom: { scaleX: 0, scaleY: 0, style: { opacity: 0 } },
            };
        };
        const tile = (size, value) =>
            ({ side: size * 0.84, corner: size * 0.18, fill: busy(value) });
        const bubble = (size, value) => {
            const side = 2 * Math.max(0.5, Math.sqrt(value) * size * 0.62);
            return {
                side,
                corner: side / 2,
                fill: css(mix(colors.palette[BLUE], colors.palette[PINK], value)),
            };
        };
        const heatmap = (chart) => ({
            calendar: calendars(chart.getWidth(), chart.getHeight()),
            series: halves.map((data, half) => ({
                id: `days-${half}`,
                type: "custom",
                coordinateSystem: "calendar",
                calendarIndex: half,
                animationDuration: 500,
                animationDelay: (index) => (index + half * halves[0].length) * 4,
                renderItem: day(tile),
                data,
            })),
        });
        const bubbles = {
            series: halves.map((_, half) => ({
                id: `days-${half}`,
                animationDurationUpdate: 900,
                animationDelayUpdate: (index) => (index + half * halves[0].length) * 2,
                renderItem: day(bubble),
            })),
        };
        return {
            title: "Calendar heatmap",
            steps: [
                { option: heatmap, duration: 3000 },
                { option: bubbles, duration: 2600, caption: "Bubble calendar" },
            ],
        };
    };

    const colorScenes = (colors) => {
        const random = generator(6);
        const NAME = "Colors";
        const FAMILIES = [
            ["Reds", 0.0], ["Oranges", 0.075], ["Yellows", 0.13], ["Greens", 0.36],
            ["Teals", 0.48], ["Blues", 0.6], ["Purples", 0.74], ["Pinks", 0.9],
        ];
        const data = FAMILIES.map(([name, hue]) => {
            const count = 4 + Math.floor(random() * 5);
            return {
                id: name,
                name,
                itemStyle: { color: css(hsl(hue, 0.7, 0.55)) },
                children: Array.from({ length: count }, (_, index) => {
                    const shade = hsl(
                        (hue + (random() - 0.5) * 0.04 + 1) % 1,
                        0.55 + random() * 0.35,
                        0.38 + (index / count) * 0.36,
                    );
                    return {
                        id: `${name} ${hex(shade)}`,
                        name: hex(shade),
                        value: 2 + Math.round(random() * 10),
                        itemStyle: { color: css(shade) },
                        label: {
                            color: luminance(shade) > 0.4
                                ? "rgba(0, 0, 0, 0.65)"
                                : "rgba(255, 255, 255, 0.8)",
                        },
                    };
                }),
            };
        });
        const treemap = {
            series: [{
                id: "treemap",
                name: NAME,
                type: "treemap",
                left: "3%",
                right: "3%",
                top: "4%",
                bottom: "15%",
                breadcrumb: { show: false },
                animationDurationUpdate: 1000,
                universalTransition: morph("colors"),
                label: { fontSize: 13 },
                levels: [
                    { itemStyle: { gapWidth: 4, borderColor: colors.background } },
                    { itemStyle: { gapWidth: 2, borderColor: colors.background } },
                ],
                data,
            }],
        };
        const into = (node) => (chart) => {
            chart.dispatchAction({
                type: "treemapRootToNode",
                seriesId: "treemap",
                targetNodeId: node,
            });
        };
        const rings = [
            {},
            {
                r0: "14%",
                r: "40%",
                label: {
                    show: true,
                    rotate: "tangential",
                    fontSize: 14,
                    color: "rgba(255, 255, 255, 0.9)",
                },
            },
            { r0: "40%", r: "60%" },
            { r0: "60%", r: "74%" },
            { r0: "74%", r: "86%" },
        ];
        // Recursively subdivide some shades into lighter outer tints for an organic sunburst rim.
        const fraying = generator(8);
        const fray = (node, color, depth) => {
            if (depth + 1 >= rings.length || fraying() > (depth === 2 ? 0.6 : 0.4)) {
                return node;
            }
            const count = Math.min(node.value, 1 + Math.floor(fraying() * 3));
            const weights = Array.from({ length: count }, () => 1 + fraying());
            const children = apportion(weights, node.value)
                .map((value, index) => {
                    const tint = mix(color, WHITE, 0.1 + 0.12 * index);
                    return fray({
                        id: `${node.id} ${index}`,
                        name: hex(tint),
                        value,
                        itemStyle: { color: css(tint) },
                    }, tint, depth + 1);
                });
            return { ...node, children };
        };
        const sunburst = {
            series: [{
                id: "sunburst",
                type: "sunburst",
                sort: null,
                animationDurationUpdate: 1000,
                universalTransition: morph("colors"),
                itemStyle: { borderColor: colors.background, borderWidth: 2 },
                label: { show: false },
                levels: rings,
                data: data.map((family) => ({
                    ...family,
                    children: family.children.map((shade) => fray(shade, rgb(shade.name), 2)),
                })),
            }],
        };
        return [
            {
                title: "Treemap",
                key: "colors",
                steps: [
                    { option: treemap, duration: 2200 },
                    { option: into("Blues"), duration: 2200 },
                    { option: into(NAME), duration: 1800 },
                ],
            },
            {
                title: "Sunburst chart",
                key: "colors",
                steps: [{ option: sunburst, duration: 3000 }],
            },
        ];
    };

    const gaugeScene = (colors) => {
        const to = (value) => ({ series: [{ id: "gauge", data: [{ value }] }] });
        const gauge = {
            series: [{
                id: "gauge",
                type: "gauge",
                center: ["50%", "55%"],
                radius: "80%",
                startAngle: 215,
                endAngle: -35,
                progress: {
                    show: true,
                    roundCap: true,
                    width: 18,
                    itemStyle: {
                        color: {
                            type: "linear",
                            x: 0,
                            y: 0,
                            x2: 1,
                            y2: 0,
                            colorStops: [
                                { offset: 0, color: colors.color(CYAN) },
                                { offset: 0.5, color: colors.color(BLUE) },
                                { offset: 1, color: colors.color(PINK) },
                            ],
                        },
                    },
                },
                axisLine: { roundCap: true, lineStyle: { width: 18, color: [[1, colors.faint]] } },
                axisTick: { distance: -40, splitNumber: 4, lineStyle: { color: colors.line } },
                splitLine: {
                    distance: -44,
                    length: 12,
                    lineStyle: { color: colors.muted, width: 2 },
                },
                axisLabel: { distance: -18, color: colors.muted, fontSize: 14 },
                pointer: { length: "64%", itemStyle: { color: colors.text } },
                anchor: {
                    show: true,
                    size: 18,
                    itemStyle: {
                        color: colors.background,
                        borderColor: colors.text,
                        borderWidth: 4,
                    },
                },
                title: { show: false },
                detail: {
                    valueAnimation: true,
                    offsetCenter: [0, "58%"],
                    fontSize: 46,
                    fontWeight: 600,
                    color: colors.text,
                },
                animationDuration: 1200,
                animationDurationUpdate: 1200,
                data: [{ value: 72 }],
            }],
        };
        return {
            title: "Gauge",
            steps: [
                { option: gauge, duration: 1600 },
                { option: to(34), duration: 1400 },
                { option: to(91), duration: 1400 },
                { option: to(58), duration: 1600 },
            ],
        };
    };

    const chordScene = (colors) => {
        const random = generator(7);
        const TEAMS = [
            ["Design", BLUE], ["Web", ORANGE], ["Mobile", PINK],
            ["Data", GREEN], ["Ops", CYAN], ["Support", PURPLE],
        ];
        const links = TEAMS.flatMap(([source], from) =>
            TEAMS.slice(from + 1)
                .filter(() => random() > 0.2)
                .map(([target]) => ({ source, target, value: 1 + Math.round(random() * 9) })));
        const chord = {
            series: [{
                id: "chord",
                type: "chord",
                radius: ["66%", "74%"],
                center: ["50%", "48%"],
                lineStyle: { color: "gradient", opacity: 0.55 },
                label: { color: colors.text, fontSize: 15, distance: 10 },
                animationDuration: 1400,
                animationEasing: "cubicOut",
                data: TEAMS.map(([name, palette]) => ({
                    name,
                    itemStyle: { color: colors.color(palette) },
                })),
                links,
            }],
        };
        return { title: "Chord diagram", steps: [{ option: chord, duration: 4200 }] };
    };

    const scenes = (colors) => [
        ...windScenes(colors),
        pointScene(colors),
        liquidScene(colors),
        wordScene(colors),
        barRaceScene(colors),
        lineScene(colors),
        calendarScene(colors),
        ...colorScenes(colors),
        gaugeScene(colors),
        chordScene(colors),
    ];

    // ---- Playback controller

    const element = document.getElementById("chart");
    const caption = document.getElementById("caption");
    const paused = document.getElementById("paused");
    document.body.style.fontFamily = FONT;
    // Matches the 250ms CSS transitions in walkthrough.html.
    const FADE = 250;
    let chart = null;
    let colors = null;
    let walk = [];
    let shown = 0;
    let drawn = null;
    let played = false;
    let timer;
    let auto = false;
    let pace = 1;
    let captionTimer;
    let decorated = 0;
    let fading;

    const name = (text) => {
        clearTimeout(captionTimer);
        if (caption.textContent === text) {
            caption.classList.add("shown");
            return;
        }
        caption.classList.remove("shown");
        captionTimer = setTimeout(() => {
            caption.textContent = text;
            caption.classList.add("shown");
        }, caption.textContent === "" ? 0 : FADE);
    };

    // Animates the current scene's decoration opacity toward `to` (0 or 1), then calls `then`.
    // Hidden pages don't fire requestAnimationFrame, so snap immediately when hidden.
    const decorate = (to, then = () => {}) => {
        cancelAnimationFrame(fading);
        const scene = drawn;
        const from = decorated;
        if (!scene?.decoration || from === to) {
            then();
            return;
        }
        if (document.hidden) {
            decorated = to;
            chart.setOption(scene.decoration(colors.faded(to)));
            then();
            return;
        }
        const length = (Math.abs(to - from) * FADE) / pace;
        const start = performance.now();
        const frame = (now) => {
            const at = Math.min(1, Math.max(0, now - start) / length);
            decorated = from + (to - from) * at;
            chart.setOption(scene.decoration(colors.faded(decorated)));
            if (at < 1) {
                fading = requestAnimationFrame(frame);
            } else {
                then();
            }
        };
        fading = requestAnimationFrame(frame);
    };

    const play = (step) => {
        const scene = walk[shown];
        const { option, duration, caption: renamed } = scene.steps[step];
        // Schedule the next step before rendering so a chart error cannot stall playback.
        timer = setTimeout(() => {
            if (step + 1 < scene.steps.length) {
                play(step + 1);
            } else {
                played = true;
                if (auto) {
                    show(shown + 1);
                }
            }
        }, duration / pace);
        if (renamed) {
            name(renamed);
        }
        if (step === 0) {
            drawn = scene;
            decorated = 0;
            if (scene.decoration) {
                chart.on("finished", function formed() {
                    chart.off("finished", formed);
                    decorate(1);
                });
            }
        }
        const value = typeof option === "function" ? option(chart) : option;
        if (step === 0) {
            // Batch the invisible initial decoration with the base chart via `lazyUpdate` so
            // ECharts renders them in one pass.
            const lazyUpdate = Boolean(scene.decoration);
            chart.setOption(
                { backgroundColor: "transparent", textStyle: { fontFamily: FONT }, ...value },
                { notMerge: true, lazyUpdate },
            );
            if (scene.decoration) {
                chart.setOption(scene.decoration(colors.faded(0)), { lazyUpdate });
            }
        } else if (value) {
            chart.setOption(value);
        }
    };

    const show = (index) => {
        clearTimeout(timer);
        chart.off("finished");
        cancelAnimationFrame(fading);
        shown = (index + walk.length) % walk.length;
        played = false;
        tgk.postMessage({ scene: shown, scenes: walk.length });
        const scene = walk[shown];
        name(scene.title);
        if (drawn === null || (drawn.key !== undefined && drawn.key === scene.key)) {
            element.style.opacity = "1";
            decorate(0, () => play(0));
            return;
        }
        element.style.opacity = "0";
        timer = setTimeout(() => {
            chart.clear();
            drawn = null;
            element.style.opacity = "1";
            play(0);
        }, FADE / pace);
    };

    tgk.onmessage = (message) => {
        if (message === null || typeof message !== "object") {
            return;
        }
        if (typeof message.pace === "number" && message.pace > 0) {
            pace = message.pace;
        }
        if (typeof message.background === "string") {
            colors = dress(message.background);
            document.body.style.color = colors.text;
            chart?.dispose();
            chart = echarts.init(element, message.theme === "dark" ? "dark" : null);
            drawn = null;
            walk = scenes(colors);
            show(shown);
        }
        if (typeof message.auto === "boolean") {
            auto = message.auto;
            paused.classList.toggle("shown", !auto);
            if (auto && played) {
                show(shown + 1);
            }
        }
        if (chart && message.scene === "next") {
            show(shown + 1);
        } else if (chart && message.scene === "previous") {
            show(shown - 1);
        }
    };

    // Debounce resize so viewport-dependent scenes restart cleanly once resizing settles.
    let resizing;
    addEventListener("resize", () => {
        if (!chart) {
            return;
        }
        chart.resize();
        clearTimeout(resizing);
        resizing = setTimeout(() => show(shown), 300);
    });
})();
