"""Headless Kitty oracle for `tgk`'s graphics protocol reference model.

Usage: kitty +launch kitty_oracle.py STREAM COLS ROWS CELL_WIDTH CELL_HEIGHT CHECKPOINT...

Replays the recorded terminal output in STREAM through a headless Kitty Screen
(COLS x ROWS cells of CELL_WIDTH x CELL_HEIGHT pixels). At each byte offset in
CHECKPOINT, prints a JSON line describing Kitty's state:

    {"offset": bytes fed,
     "replies": [graphics replies emitted since the previous checkpoint, between ESC _ and ESC \\],
     "images": {client_id: {"width", "height", "channels",
                            "pixels": base64 string, or null if unchanged since the previous checkpoint}},
     "layers": [{"image": client_id, "z", "source": [left, top, right, bottom] in image pixels,
                 "destination": [left, top, right, bottom] in screen pixels}]}
"""

import base64
import hashlib
import json
import re
import sys

from kitty.config import finalize_keys, finalize_mouse_mappings
from kitty.fast_data_types import Screen, set_options
from kitty.options.parse import merge_result_dicts
from kitty.options.types import Options, defaults


class Callbacks:
    """Minimal Screen callback stub that buffers terminal replies and ignores other hooks."""

    def __init__(self):
        self.written = bytearray()

    def write(self, data):
        self.written += bytes(data)

    def __getattr__(self, name):
        return lambda *args, **kwargs: None


def main(arguments):
    stream_path, cols, rows, cell_width, cell_height = arguments[:5]
    cols, rows, cell_width, cell_height = int(cols), int(rows), int(cell_width), int(cell_height)
    checkpoints = [int(offset) for offset in arguments[5:]]
    with open(stream_path, 'rb') as f:
        stream = f.read()

    options = Options(merge_result_dicts(defaults._asdict(), {}))
    finalize_keys(options, {})
    finalize_mouse_mappings(options, {})
    set_options(options)
    callbacks = Callbacks()
    screen = Screen(callbacks, rows, cols, 100, cell_width, cell_height, 0, callbacks)

    ids = sorted({int(match) for match in re.findall(rb'\x1b_G[^;\x1b]*?\bi=(\d+)', stream)})
    digests = {}
    fed = 0
    for checkpoint in checkpoints:
        data = memoryview(stream)[fed:checkpoint]
        while data:
            buffer = screen.test_create_write_buffer()
            count = screen.test_commit_write_buffer(data, buffer)
            data = data[count:]
            screen.test_parse_written_data(None)
        fed = checkpoint

        replies = [
            reply.decode('utf-8', 'replace')
            for reply in re.findall(rb'\x1b_(G.*?)\x1b\\', bytes(callbacks.written), re.S)
        ]
        callbacks.written.clear()

        images = {}
        client_ids = {}
        for image_id in ids:
            image = screen.grman.image_for_client_id(image_id)
            if image is None:
                digests.pop(image_id, None)
                continue
            pixels = image['data']
            digest = hashlib.sha256(pixels).digest()
            changed = digests.get(image_id) != digest
            digests[image_id] = digest
            images[str(image_id)] = {
                'width': image['width'],
                'height': image['height'],
                'channels': len(pixels) // max(1, image['width'] * image['height']),
                'pixels': base64.b64encode(pixels).decode('ascii') if changed else None,
            }
            client_ids[image['internal_id']] = image_id

        screen.update_only_line_graphics_data()
        # With origin (0, 0) and cell-pixel step sizes, Kitty returns destination rects in screen
        # pixels with y pointing upward, so negate top/bottom below.
        rendered = screen.grman.update_layers(
            0, 0.0, 0.0, float(cell_width), float(cell_height), cols, rows, cell_width, cell_height
        )
        layers = []
        for layer in rendered:
            image_id = client_ids.get(layer['image_id'])
            if image_id is None:
                raise SystemExit(f'kitty rendered an image ID not present in stream: {layer}')
            image = images[str(image_id)]
            source, destination = layer['src_rect'], layer['dest_rect']
            layers.append({
                'image': image_id,
                'z': layer['z_index'],
                'source': [
                    source['left'] * image['width'],
                    source['top'] * image['height'],
                    source['right'] * image['width'],
                    source['bottom'] * image['height'],
                ],
                'destination': [
                    destination['left'],
                    -destination['top'],
                    destination['right'],
                    -destination['bottom'],
                ],
            })

        print(json.dumps({'offset': fed, 'replies': replies, 'images': images, 'layers': layers}))
        sys.stdout.flush()


if __name__ == '__main__':
    main(sys.argv[1:])
