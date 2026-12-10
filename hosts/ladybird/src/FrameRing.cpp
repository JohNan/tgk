/*
 * SPDX-License-Identifier: MIT
 */

#include <AK/Format.h>
#include <fcntl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#include "FrameRing.h"
#include "Pixels.h"

namespace TgkHost {

// Collapse damage lists to a single bounding box once they exceed this many rectangles.
static constexpr size_t max_rects = 8;

static void add_rect(Vector<Gfx::IntRect>& rects, Gfx::IntRect rect)
{
    if (rect.is_empty())
        return;
    for (auto const& existing : rects) {
        if (existing.contains(rect))
            return;
    }
    rects.remove_all_matching([&](auto const& existing) { return rect.contains(existing); });
    rects.append(rect);
    if (rects.size() > max_rects) {
        auto bounds = rects.first();
        for (auto const& existing : rects)
            bounds = bounds.united(existing);
        rects.clear();
        rects.append(bounds);
    }
}

ErrorOr<NonnullOwnPtr<FrameRing>> FrameRing::map(TgkProtocol::Ring const& ring)
{
    if (ring.slots == 0 || ring.slot_len == 0)
        return Error::from_string_literal("frame ring must have non-zero slots and slot length");
    if (ring.slot_len > NumericLimits<size_t>::max() / ring.slots)
        return Error::from_string_literal("frame ring size overflows address space");
    auto length = static_cast<size_t>(ring.slot_len) * ring.slots;

    auto name = ring.name.to_byte_string();
    int fd = shm_open(name.characters(), O_RDWR, 0);
    if (fd < 0)
        return Error::from_errno(errno);
    struct stat status { };
    if (fstat(fd, &status) < 0) {
        auto error = Error::from_errno(errno);
        ::close(fd);
        return error;
    }
    if (status.st_size < 0 || static_cast<u64>(status.st_size) < length) {
        ::close(fd);
        return Error::from_string_literal("frame ring shared-memory object is smaller than declared");
    }
    auto* memory = mmap(nullptr, length, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    auto error = memory == MAP_FAILED ? errno : 0;
    ::close(fd);
    if (memory == MAP_FAILED)
        return Error::from_errno(error);
    return adopt_own(*new FrameRing(static_cast<u8*>(memory), length, ring));
}

FrameRing::FrameRing(u8* memory, size_t length, TgkProtocol::Ring const& ring)
    : m_memory(memory)
    , m_length(length)
    , m_generation(ring.generation)
    , m_slot_length(ring.slot_len)
{
    m_slots.resize(ring.slots);
}

FrameRing::~FrameRing()
{
    munmap(m_memory, m_length);
}

void FrameRing::add_damage(Gfx::IntRect damage, Gfx::IntSize size)
{
    if (size != m_size) {
        m_size = size;
        damage_all();
        return;
    }
    damage.intersect({ {}, size });
    for (auto& slot : m_slots)
        add_rect(slot.stale, damage);
    add_rect(m_unsent, damage);
}

void FrameRing::damage_all()
{
    Gfx::IntRect whole { {}, m_size };
    for (auto& slot : m_slots) {
        slot.stale.clear();
        add_rect(slot.stale, whole);
    }
    m_unsent.clear();
    add_rect(m_unsent, whole);
}

Optional<TgkProtocol::Frame> FrameRing::write(Gfx::Bitmap const& bitmap, Gfx::IntSize size, double device_pixel_ratio)
{
    if (size != m_size) {
        m_size = size;
        damage_all();
    }
    if (m_unsent.is_empty())
        return {};
    if (!fits(m_size)) {
        if (!m_warned_too_small)
            warnln("tgk-ladybird-host: {} frame does not fit in ring {} slot", m_size, m_generation);
        m_warned_too_small = true;
        return {};
    }
    m_warned_too_small = false;
    auto index = free_slot();
    if (!index.has_value())
        return {};
    auto stride = static_cast<size_t>(m_size.width()) * 4;
    auto& slot = m_slots[*index];
    auto* base = m_memory + *index * m_slot_length;
    for (auto const& stale : slot.stale) {
        auto rect = stale.intersected({ {}, m_size });
        if (!rect.is_empty())
            copy_bgra(bitmap, rect, base + static_cast<size_t>(rect.y()) * stride + static_cast<size_t>(rect.x()) * 4, stride);
    }
    slot.stale.clear();
    slot.in_use = true;

    TgkProtocol::Frame frame;
    frame.generation = m_generation;
    frame.slot = static_cast<u32>(*index);
    frame.size = { static_cast<u32>(m_size.width()), static_cast<u32>(m_size.height()) };
    frame.stride = static_cast<u32>(stride);
    frame.alpha = alpha_of(bitmap);
    frame.device_pixel_ratio = device_pixel_ratio;
    for (auto const& rect : m_unsent) {
        frame.damage.append({ static_cast<u32>(rect.x()), static_cast<u32>(rect.y()), static_cast<u32>(rect.width()), static_cast<u32>(rect.height()) });
    }
    m_unsent.clear();
    return frame;
}

bool FrameRing::fits(Gfx::IntSize size) const
{
    return static_cast<u64>(size.width()) * 4 * static_cast<u64>(size.height()) <= m_slot_length;
}

Optional<size_t> FrameRing::free_slot() const
{
    return m_slots.find_first_index_if([](auto const& slot) { return !slot.in_use; });
}

Optional<TgkProtocol::Picture> FrameRing::write_picture(Gfx::Bitmap const& bitmap, Gfx::IntSize size, double device_pixel_ratio)
{
    auto index = free_slot();
    if (!index.has_value())
        return {};
    auto& slot = m_slots[*index];
    auto stride = static_cast<size_t>(size.width()) * 4;
    if (!size.is_empty())
        copy_bgra(bitmap, { {}, size }, m_memory + *index * m_slot_length, stride);
    slot.in_use = true;
    // Mark the slot fully stale since the screenshot overwrote the previous frame contents.
    slot.stale.clear();
    add_rect(slot.stale, { {}, m_size });

    TgkProtocol::Picture picture;
    picture.generation = m_generation;
    picture.slot = static_cast<u32>(*index);
    picture.size = { static_cast<u32>(size.width()), static_cast<u32>(size.height()) };
    picture.stride = static_cast<u32>(stride);
    picture.alpha = alpha_of(bitmap);
    picture.device_pixel_ratio = device_pixel_ratio;
    return picture;
}

bool FrameRing::release(u32 slot)
{
    if (slot >= m_slots.size() || !m_slots[slot].in_use)
        return false;
    m_slots[slot].in_use = false;
    return true;
}

}
