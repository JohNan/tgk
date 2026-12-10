/*
 * SPDX-License-Identifier: MIT
 */

#include "Pixels.h"

namespace TgkHost {

void copy_bgra(Gfx::Bitmap const& bitmap, Gfx::IntRect rect, u8* destination, size_t destination_stride)
{
    VERIFY(bitmap.rect().contains(rect));
    auto const width = static_cast<size_t>(rect.width());
    auto const format = bitmap.format();
    for (int y = rect.top(); y < rect.bottom(); ++y) {
        auto const* source = bitmap.scanline_u8(y) + static_cast<size_t>(rect.left()) * 4;
        auto* target = destination + static_cast<size_t>(y - rect.top()) * destination_stride;
        switch (format) {
        case Gfx::BitmapFormat::BGRA8888:
            __builtin_memcpy(target, source, width * 4);
            break;
        case Gfx::BitmapFormat::BGRx8888:
            for (size_t x = 0; x < width * 4; x += 4) {
                target[x] = source[x];
                target[x + 1] = source[x + 1];
                target[x + 2] = source[x + 2];
                target[x + 3] = 0xff;
            }
            break;
        case Gfx::BitmapFormat::RGBA8888:
        case Gfx::BitmapFormat::RGBx8888: {
            auto const opaque = format == Gfx::BitmapFormat::RGBx8888;
            for (size_t x = 0; x < width * 4; x += 4) {
                target[x] = source[x + 2];
                target[x + 1] = source[x + 1];
                target[x + 2] = source[x];
                target[x + 3] = opaque ? 0xff : source[x + 3];
            }
            break;
        }
        case Gfx::BitmapFormat::Invalid:
            VERIFY_NOT_REACHED();
        }
    }
}

TgkProtocol::Alpha alpha_of(Gfx::Bitmap const& bitmap)
{
    switch (bitmap.alpha_type()) {
    case Gfx::AlphaType::Premultiplied:
        return TgkProtocol::Alpha::Premultiplied;
    case Gfx::AlphaType::Unpremultiplied:
        return TgkProtocol::Alpha::Straight;
    }
    VERIFY_NOT_REACHED();
}

}
