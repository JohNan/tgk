// Page bridge between web content and tgk.
// Injected by tgk-ladybird-host after page load (and included directly by generated pages so
// `window.tgk` is available immediately). Exposes:
//
//   tgk.postMessage(value)  send a JSON value to tgk
//   tgk.rendered()          signal that the page has finished rendering and painted
//   tgk.error(text)         report an error to tgk
//   tgk.onmessage           handler for values sent from tgk
//
// Transport note: messages travel over `console.debug`, where Ladybird caps individual string
// arguments at 1024 UTF-16 code units, calls at 100 arguments, and buffered pre-attach console
// messages at 8192 code units. Payloads are therefore split into <=1000-unit chunks (without
// splitting surrogate pairs) and sent at most 7 chunks per console call.
//
// SPDX-License-Identifier: MIT

(() => {
    "use strict";
    if (window.tgk) {
        return;
    }
    const marker = "\u0001tgk";
    const partLength = 1000;
    const partsPerCall = 7;
    // Capture console.debug before page scripts can override `console`.
    const send = console.debug.bind(console);

    const post = (kind, text) => {
        const parts = [];
        let at = 0;
        do {
            let end = Math.min(at + partLength, text.length);
            const last = text.charCodeAt(end - 1);
            if (end < text.length && last >= 0xd800 && last <= 0xdbff) {
                end -= 1;
            }
            parts.push(text.slice(at, end));
            at = end;
        } while (at < text.length);
        for (let first = 0; first < parts.length; first += partsPerCall) {
            const more = first + partsPerCall < parts.length ? "1" : "0";
            send(marker, kind, more, ...parts.slice(first, first + partsPerCall));
        }
    };

    const describe = (error) => (error && error.stack ? String(error.stack) : String(error));

    const animationFrames = (count) =>
        new Promise((resolve) => {
            const step = (left) => (left === 0 ? resolve() : requestAnimationFrame(() => step(left - 1)));
            step(count);
        });

    const matches = (selector) =>
        new Promise((resolve) => {
            if (document.querySelector(selector)) {
                resolve();
                return;
            }
            const observer = new MutationObserver(() => {
                if (document.querySelector(selector)) {
                    observer.disconnect();
                    resolve();
                }
            });
            observer.observe(document, { childList: true, subtree: true, attributes: true });
        });

    // Waits for web fonts, an optional CSS selector, an optional delay, and 3 animation frames so
    // the final layout is painted before capture.
    const settle = async ({ selector, delay } = {}) => {
        // When navigation fails, Ladybird loads `about:error` with the reason in the title/<p>.
        if (location.href === "about:error") {
            const why = document.querySelector("p");
            const said = [document.title, why && why.textContent.trim()];
            return { notLoaded: said.filter(Boolean).join(": ") };
        }
        if (document.fonts) {
            await document.fonts.ready;
        }
        if (selector) {
            await matches(selector);
        }
        if (delay) {
            await new Promise((resolve) => setTimeout(resolve, delay));
        }
        await animationFrames(3);
    };

    window.tgk = {
        onmessage: null,
        postMessage(value) {
            post("message", JSON.stringify(value === undefined ? null : value));
        },
        async rendered() {
            await settle();
            post("rendered", "");
        },
        error(text) {
            post("error", String(text));
        },
        // Internal entry points invoked by tgk-ladybird-host.
        _receive(value) {
            if (typeof window.tgk.onmessage === "function") {
                try {
                    window.tgk.onmessage(value);
                } catch (error) {
                    post("error", describe(error));
                }
            }
        },
        _settle: settle,
        async _evaluate(request, expression) {
            let reply;
            try {
                const value = await expression();
                reply = { request, value: value === undefined ? null : value };
            } catch (error) {
                reply = { request, error: describe(error) };
            }
            let text;
            try {
                text = JSON.stringify(reply);
            } catch (error) {
                text = JSON.stringify({ request, error: describe(error) });
            }
            post("reply", text);
        },
    };
})();
