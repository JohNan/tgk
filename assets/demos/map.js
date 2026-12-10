// Procedural 256px-tile map for map.html (terrain, roads, and towns generated from value noise).
// Supports drag-with-inertia, wheel panning, and circular auto-panning controlled via
// `{ auto: true/false }` messages (grabbing the map stops auto-pan and notifies tg).
//
// Terrain is sampled every 4px and scaled smoothly. While panning, at most `TILES_PER_FRAME`
// new tiles are rasterized per frame (unloaded tiles show their center color as a placeholder)
// so frame times stay smooth.
//
// SPDX-License-Identifier: MIT

(() => {
    "use strict";
    const TILE = 256;
    const SAMPLES = 64;
    const CACHED_TILES = 400;
    const TILES_PER_FRAME = 4;
    const LAND = 0.46;
    const INLAND = 0.475;
    const FRICTION = 0.94;
    const AUTO_SPEED = 900;
    const AUTO_TURN = 7;

    const canvas = document.getElementById("map");
    const where = document.getElementById("where");
    const context = canvas.getContext("2d");
    let ratio = 1;
    // Initial top-left world coordinate (CSS pixels): starts on a coastline with inland hills.
    let x = -1536;
    let y = -4096;
    let velocity = { x: 0, y: 0 };
    let drag = null;
    let auto = null;
    let frame = null;
    const tiles = new Map();

    const hash = (a, b) => {
        let h = Math.imul(a, 0x27d4eb2d) ^ Math.imul(b, 0x165667b1);
        h = Math.imul(h ^ (h >>> 15), 0x85ebca6b);
        h = Math.imul(h ^ (h >>> 13), 0xc2b2ae35);
        return ((h ^ (h >>> 16)) >>> 0) / 4294967296;
    };
    const lattice = new Float32Array(256 * 256);
    for (let index = 0; index < lattice.length; index++) {
        lattice[index] = hash(index & 255, index >>> 8);
    }

    const noise = (px, py, cell, seed) => {
        const fx = px / cell;
        const fy = py / cell;
        const gx = Math.floor(fx);
        const gy = Math.floor(fy);
        const sx = (fx - gx) * (fx - gx) * (3 - 2 * (fx - gx));
        const sy = (fy - gy) * (fy - gy) * (3 - 2 * (fy - gy));
        const x0 = (gx + seed) & 255;
        const x1 = (x0 + 1) & 255;
        const y0 = ((gy + seed * 7) & 255) << 8;
        const y1 = (y0 + 256) & 0xff00;
        const top = lattice[y0 | x0] * (1 - sx) + lattice[y0 | x1] * sx;
        const bottom = lattice[y1 | x0] * (1 - sx) + lattice[y1 | x1] * sx;
        return top * (1 - sy) + bottom * sy;
    };

    const height = (px, py) =>
        noise(px, py, 1024, 11) * 0.5 + noise(px, py, 256, 23) * 0.33 + noise(px, py, 64, 37) * 0.17;

    // Elevation palette: deep water, shallow water, sand, wet/dry grass, scrub, rock, snow.
    const color = (h, wet) => {
        if (h < 0.41) return [0x16, 0x32, 0x4f];
        if (h < LAND) return [0x1f, 0x4e, 0x79];
        if (h < INLAND) return [0xd9, 0xc5, 0x8b];
        if (h < 0.56) return wet > 0.55 ? [0x2f, 0x6b, 0x3a] : [0x4f, 0x8f, 0x3e];
        if (h < 0.62) return [0x6c, 0x7d, 0x4c];
        if (h < 0.71) return [0x7d, 0x74, 0x66];
        return [0xe6, 0xec, 0xef];
    };
    const css = ([r, g, b]) => `rgb(${r}, ${g}, ${b})`;

    const samples = document.createElement("canvas");
    samples.width = samples.height = SAMPLES;
    const sampled = samples.getContext("2d");
    const pixels = sampled.createImageData(SAMPLES, SAMPLES);

    const road = (g, left, top, [x0, y0], [x1, y1]) => {
        g.beginPath();
        let open = false;
        for (let index = 0; index <= SAMPLES; index++) {
            const px = x0 + ((x1 - x0) * index) / SAMPLES;
            const py = y0 + ((y1 - y0) * index) / SAMPLES;
            if (height(left + px, top + py) < LAND) {
                open = false;
            } else if (open) {
                g.lineTo(px, py);
            } else {
                g.moveTo(px, py);
                open = true;
            }
        }
        g.stroke();
    };

    const drawTile = (tx, ty) => {
        const left = tx * TILE;
        const top = ty * TILE;
        const step = TILE / SAMPLES;
        for (let sy = 0; sy < SAMPLES; sy++) {
            for (let sx = 0; sx < SAMPLES; sx++) {
                const px = left + (sx + 0.5) * step;
                const py = top + (sy + 0.5) * step;
                const [r, g, b] = color(height(px, py), noise(px, py, 256, 51));
                const at = (sy * SAMPLES + sx) * 4;
                pixels.data[at] = r;
                pixels.data[at + 1] = g;
                pixels.data[at + 2] = b;
                pixels.data[at + 3] = 255;
            }
        }
        sampled.putImageData(pixels, 0, 0);
        const tile = document.createElement("canvas");
        tile.width = tile.height = Math.round(TILE * ratio);
        const g = tile.getContext("2d");
        g.scale(ratio, ratio);
        g.imageSmoothingEnabled = true;
        g.drawImage(samples, 0, 0, TILE, TILE);
        g.strokeStyle = "rgba(255, 236, 179, 0.85)";
        g.lineWidth = 3;
        g.lineCap = "round";
        if (((tx % 3) + 3) % 3 === 0) {
            road(g, left, top, [TILE / 2, 0], [TILE / 2, TILE]);
        }
        if (((ty % 4) + 4) % 4 === 0) {
            road(g, left, top, [0, TILE / 2], [TILE, TILE / 2]);
        }
        const cx = 40 + hash(tx * 3 + 1, ty) * (TILE - 80);
        const cy = 40 + hash(tx * 3 + 2, ty) * (TILE - 80);
        if (hash(tx * 3, ty) > 0.6 && height(left + cx, top + cy) >= INLAND) {
            g.fillStyle = "#c0392b";
            g.beginPath();
            g.arc(cx, cy, 5, 0, Math.PI * 2);
            g.fill();
            g.fillStyle = "#ffffff";
            g.font = "bold 12px sans-serif";
            g.fillText(`Town ${tx},${ty}`, cx + 8, cy + 4);
        }
        return tile;
    };

    const tileAt = (tx, ty, budget) => {
        const key = `${tx},${ty}`;
        let tile = tiles.get(key);
        if (tile) {
            // Refresh LRU order.
            tiles.delete(key);
        } else if (budget.left > 0) {
            budget.left -= 1;
            tile = drawTile(tx, ty);
            if (tiles.size >= CACHED_TILES) {
                tiles.delete(tiles.keys().next().value);
            }
        } else {
            return null;
        }
        tiles.set(key, tile);
        return tile;
    };

    const draw = (limit) => {
        const width = canvas.clientWidth;
        const tall = canvas.clientHeight;
        const budget = { left: limit };
        let missing = false;
        // Snap edges to integer device pixels so adjacent tiles never show subpixel seams.
        const device = (value) => Math.round(value * ratio);
        for (let ty = Math.floor(y / TILE); ty * TILE < y + tall; ty++) {
            for (let tx = Math.floor(x / TILE); tx * TILE < x + width; tx++) {
                const dx = device(tx * TILE - x);
                const dy = device(ty * TILE - y);
                const size = [device((tx + 1) * TILE - x) - dx, device((ty + 1) * TILE - y) - dy];
                const tile = tileAt(tx, ty, budget);
                if (tile) {
                    context.drawImage(tile, dx, dy, size[0], size[1]);
                } else {
                    missing = true;
                    const middle = (tx + 0.5) * TILE;
                    const center = (ty + 0.5) * TILE;
                    context.fillStyle = css(color(height(middle, center), noise(middle, center, 256, 51)));
                    context.fillRect(dx, dy, size[0], size[1]);
                }
            }
        }
        where.textContent = `${Math.round(x)}, ${Math.round(y)} · drag to pan`;
        return missing;
    };

    let last = null;
    const step = (time) => {
        const elapsed = last === null ? 1 / 60 : Math.min((time - last) / 1000, 0.1);
        last = time;
        frame = null;
        if (auto) {
            auto.angle += (elapsed * Math.PI * 2) / AUTO_TURN;
            x += Math.cos(auto.angle) * AUTO_SPEED * elapsed;
            y += Math.sin(auto.angle) * AUTO_SPEED * elapsed;
        } else if (!drag) {
            x -= velocity.x * elapsed * 60;
            y -= velocity.y * elapsed * 60;
            velocity.x *= FRICTION;
            velocity.y *= FRICTION;
            if (Math.hypot(velocity.x, velocity.y) < 0.2) {
                velocity = { x: 0, y: 0 };
            }
        }
        const missing = draw(TILES_PER_FRAME);
        if (auto || missing || (!drag && (velocity.x || velocity.y))) {
            frame = requestAnimationFrame(step);
        } else {
            last = null;
        }
    };

    const animate = () => {
        if (frame === null) {
            frame = requestAnimationFrame(step);
        }
    };

    const resize = () => {
        const changed = ratio !== (window.devicePixelRatio || 1);
        ratio = window.devicePixelRatio || 1;
        canvas.width = Math.round(canvas.clientWidth * ratio);
        canvas.height = Math.round(canvas.clientHeight * ratio);
        if (changed) {
            tiles.clear();
        }
        // Populate all visible tiles immediately on initial layout or resize.
        if (draw(Infinity)) {
            animate();
        }
    };

    canvas.addEventListener("pointerdown", (event) => {
        canvas.setPointerCapture(event.pointerId);
        canvas.classList.add("dragging");
        if (auto) {
            auto = null;
            tgk.postMessage({ auto: false });
        }
        velocity = { x: 0, y: 0 };
        drag = { x: event.clientX, y: event.clientY, time: event.timeStamp };
    });
    canvas.addEventListener("pointermove", (event) => {
        if (!drag) {
            return;
        }
        const dx = event.clientX - drag.x;
        const dy = event.clientY - drag.y;
        const elapsed = Math.max(event.timeStamp - drag.time, 1);
        x -= dx;
        y -= dy;
        // Exponentially smoothed velocity in pixels per 60fps frame.
        velocity = {
            x: velocity.x * 0.5 + ((dx / elapsed) * 1000 / 60) * 0.5,
            y: velocity.y * 0.5 + ((dy / elapsed) * 1000 / 60) * 0.5,
        };
        drag = { x: event.clientX, y: event.clientY, time: event.timeStamp };
        animate();
    });
    const release = (event) => {
        if (!drag) {
            return;
        }
        // Cancel inertia if the pointer paused for >100 ms before releasing.
        if (event.timeStamp - drag.time > 100) {
            velocity = { x: 0, y: 0 };
        }
        drag = null;
        canvas.classList.remove("dragging");
        animate();
    };
    canvas.addEventListener("pointerup", release);
    canvas.addEventListener("pointercancel", release);
    canvas.addEventListener(
        "wheel",
        (event) => {
            event.preventDefault();
            x += event.deltaX;
            y += event.deltaY;
            animate();
        },
        { passive: false },
    );
    addEventListener("resize", resize);

    tgk.onmessage = (message) => {
        if (message && message.auto === true) {
            auto = auto || { angle: 0 };
            animate();
        } else if (message && message.auto === false) {
            auto = null;
            velocity = { x: 0, y: 0 };
        }
    };

    resize();
    tgk.rendered();
})();
