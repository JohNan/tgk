// Runner for official ECharts examples as static golden snapshots.
// Receives `{ code, data, theme, renderer, background }` over `window.tgk`, executes `code` with
// `myChart`, `app`, `setTimeout`, `setInterval`, `clearTimeout`, `ROOT_PATH`, and stubbed
// `$.get`/`$.getJSON` backed by `data`, seeds `Math.random` for determinism, suppresses
// `setInterval` ticks, and calls `tgk.rendered()` once all async requests, pending timeouts, and
// ECharts draws settle.
//
// SPDX-License-Identifier: MIT

(() => {
    "use strict";
    // Virtual base URL expected by ECharts examples; intercepted by `request()` below.
    const ROOT_PATH = "https://example.invalid/examples";
    const SEED = 0x2545f491;
    const nativeSetTimeout = window.setTimeout.bind(window);
    const nativeClearTimeout = window.clearTimeout.bind(window);

    let started = false;
    let data = {};
    let ran = false;
    let pending = 0;
    let rendered = false;

    // Seeded mulberry32 PRNG for deterministic golden output.
    const random = (seed) => () => {
        seed = (seed + 0x6d2b79f5) | 0;
        let mixed = Math.imul(seed ^ (seed >>> 15), 1 | seed);
        mixed = (mixed + Math.imul(mixed ^ (mixed >>> 7), 61 | mixed)) ^ mixed;
        return ((mixed ^ (mixed >>> 14)) >>> 0) / 4294967296;
    };

    const settle = () => {
        if (!ran || pending > 0 || rendered) {
            return;
        }
        tgkCharts.whenDrawn(() => {
            if (pending === 0 && !rendered) {
                rendered = true;
                tgk.rendered();
            }
        });
    };

    // Tracks an async callback in `pending` until it runs or is cancelled.
    const awaited = (then) => {
        pending += 1;
        let waiting = true;
        const done = () => {
            if (waiting) {
                waiting = false;
                pending -= 1;
                settle();
            }
        };
        const run = (...args) => {
            try {
                then(...args);
            } finally {
                done();
            }
        };
        run.cancel = done;
        return run;
    };

    // Emulates `$.get(url, [data], [success], [type])` asynchronously from preloaded `data`.
    const request = (url, ...rest) => {
        const success = rest.find((argument) => typeof argument === "function");
        const address = String(url);
        const path = address.startsWith(ROOT_PATH) ? address.slice(ROOT_PATH.length) : null;
        nativeSetTimeout(
            awaited(() => {
                if (path === null || !Object.hasOwn(data, path)) {
                    tgk.error(`example requested missing data URL: ${address}`);
                } else if (success) {
                    success(JSON.parse(data[path]));
                }
            }),
            0,
        );
    };

    const jquery = () => {
        throw new Error("only $.get and $.getJSON are supported (jQuery is not loaded)");
    };
    jquery.get = request;
    jquery.getJSON = request;
    window.$ = jquery;

    // Wraps `setTimeout`/`clearTimeout` so we wait for pending timeouts before capturing, while
    // stubbing `setInterval` with negative IDs so periodic updates never run in still snapshots.
    const timers = () => {
        const timeouts = new Map();
        let suspended = 0;
        const timeout = (callback, delay, ...args) => {
            const run = awaited(() => {
                timeouts.delete(id);
                if (typeof callback === "function") {
                    callback(...args);
                }
            });
            const id = nativeSetTimeout(run, delay);
            timeouts.set(id, run);
            return id;
        };
        const interval = () => {
            suspended -= 1;
            return suspended;
        };
        const clear = (id) => {
            nativeClearTimeout(id);
            timeouts.get(id)?.cancel();
            timeouts.delete(id);
        };
        return [timeout, interval, clear];
    };

    const start = (spec) => {
        data = spec.data !== null && typeof spec.data === "object" ? spec.data : {};
        Math.random = random(SEED);
        const chart = tgkCharts.init(document.getElementById("chart"), { ...spec, still: true });
        const [timeout, interval, clear] = timers();
        const run = new Function(
            "myChart",
            "app",
            "setTimeout",
            "setInterval",
            "clearTimeout",
            "ROOT_PATH",
            `var option;\n${spec.code}\nreturn option;`,
        );
        try {
            const option = run(chart, {}, timeout, interval, clear, ROOT_PATH);
            if (option !== null && typeof option === "object") {
                chart.setOption(option, true);
            }
        } finally {
            ran = true;
            settle();
        }
    };

    tgk.onmessage = (message) => {
        if (started || message === null || typeof message !== "object") {
            return;
        }
        started = true;
        try {
            start(message);
        } catch (error) {
            // Report only the error message; the stack trace only points into our eval wrapper.
            tgk.error(String(error));
        }
    };
})();
