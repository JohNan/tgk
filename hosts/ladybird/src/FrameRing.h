/*
 * Shared-memory frame ring mapped from tgk. Tracks per-slot stale damage (buffer age) so each
 * frame copy only updates changed regions, and never overwrites a slot until tgk releases it.
 *
 * SPDX-License-Identifier: MIT
 */

#pragma once

#include <AK/NonnullOwnPtr.h>
#include <AK/Optional.h>
#include <AK/Vector.h>
#include <LibGfx/Bitmap.h>
#include <LibGfx/Rect.h>

#include "Protocol.h"

namespace TgkHost {

class FrameRing {
    AK_MAKE_NONCOPYABLE(FrameRing);
    AK_MAKE_NONMOVABLE(FrameRing);

public:
    AK_ALLOC_WITH_KMALLOC;

    static ErrorOr<NonnullOwnPtr<FrameRing>> map(TgkProtocol::Ring const&);
    ~FrameRing();

    u32 generation() const { return m_generation; }

    void add_damage(Gfx::IntRect damage, Gfx::IntSize size);
    void damage_all();

    // Copies stale regions from the top-left `size` pixels of `bitmap` into a free slot and
    // returns the Frame message, or an empty optional if nothing is dirty, no slot is free, or the
    // frame does not fit.
    Optional<TgkProtocol::Frame> write(Gfx::Bitmap const& bitmap, Gfx::IntSize size, double device_pixel_ratio);

    bool fits(Gfx::IntSize size) const;

    // Copies the full top-left `size` pixels of `bitmap` into a free slot for a one-off screenshot,
    // marking the slot fully stale for subsequent live frames.
    Optional<TgkProtocol::Picture> write_picture(Gfx::Bitmap const& bitmap, Gfx::IntSize size, double device_pixel_ratio);

    // Marks `slot` available again; returns false if `slot` is out of range or was not in use.
    bool release(u32 slot);

private:
    struct Slot {
        bool in_use { false };
        Vector<Gfx::IntRect> stale;
    };

    FrameRing(u8* memory, size_t length, TgkProtocol::Ring const&);

    Optional<size_t> free_slot() const;

    u8* m_memory { nullptr };
    size_t m_length { 0 };
    u32 m_generation { 0 };
    u64 m_slot_length { 0 };
    Vector<Slot> m_slots;
    // Damage accumulated since the last frame delivered to tgk.
    Vector<Gfx::IntRect> m_unsent;
    Gfx::IntSize m_size;
    bool m_warned_too_small { false };
};

}
