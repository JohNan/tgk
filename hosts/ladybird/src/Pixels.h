/*
 * Pixel format conversion from Ladybird bitmaps to 8-bit BGRA for tgk.
 *
 * SPDX-License-Identifier: MIT
 */

#pragma once

#include <AK/Types.h>
#include <LibGfx/Bitmap.h>
#include <LibGfx/Rect.h>

#include "Protocol.h"

namespace TgkHost {

// Copies `rect` (must lie within `bitmap`) into `destination` as BGRA8 with row stride
// `destination_stride`, filling opaque alpha for RGBx/BGRx and swapping R/B for RGBA/RGBx.
void copy_bgra(Gfx::Bitmap const& bitmap, Gfx::IntRect rect, u8* destination, size_t destination_stride);

TgkProtocol::Alpha alpha_of(Gfx::Bitmap const& bitmap);

}
