/*
 * SPDX-License-Identifier: MIT
 */

#include <AK/Format.h>
#include <LibIPC/TransportHandle.h>
#include <LibWebView/ImageDecoderManager.h>

#include "ImageDecoding.h"
#include "Pixels.h"

namespace TgkHost {

// Dedicated client ID ("tgk\0\0\0\0\x01") well outside Ladybird's own process ID range.
static constexpr u64 decoder_client_id = 0x7467'6b00'0000'0001;

static constexpr size_t max_decoded_bytes = 512 * MiB;
static constexpr u32 max_frames = 10'000;
static constexpr size_t chunk_size = 4 * MiB;

static bool too_large(Gfx::IntSize size, size_t count)
{
    auto const frame_bytes = static_cast<size_t>(size.width()) * static_cast<size_t>(size.height()) * 4;
    return frame_bytes > 0 && count > max_decoded_bytes / frame_bytes;
}

ImageDecoding::ImageDecoding(Channel& channel)
    : m_channel(channel)
{
}

ErrorOr<NonnullRefPtr<ImageDecoderClient::Client>> ImageDecoding::client()
{
    if (m_client && m_client->is_open())
        return *m_client;
    auto handle = TRY(WebView::ImageDecoderManager::the().connect_new_client(decoder_client_id, nullptr, {}));
    auto client = make_ref_counted<ImageDecoderClient::Client>(TRY(handle.create_transport()));
    auto* identity = client.ptr();
    client->on_animation_frames_decoded = [this](i64 session, Vector<NonnullRefPtr<Gfx::Bitmap>> bitmaps) {
        animation_frames(session, move(bitmaps));
    };
    client->on_animation_decode_failed = [this](i64 session, String reason) {
        if (auto animation = m_animations.take(session); animation.has_value())
            fail(animation->request, reason);
    };
    client->on_death = [this, identity] {
        // Ignore death notifications from a client we already replaced.
        if (m_client.ptr() != identity)
            return;
        for (auto const& [session, animation] : m_animations)
            fail(animation.request, "image decoder exited unexpectedly"sv);
        m_animations.clear();
        m_client = nullptr;
    };
    m_client = client;
    return client;
}

void ImageDecoding::decode(u32 request, ByteBuffer const& bytes)
{
    auto client = this->client();
    if (client.is_error()) {
        fail(request, ByteString::formatted("failed to start image decoder: {}", client.error()));
        return;
    }
    (void)client.value()->decode_image(
        bytes,
        [this, request](ImageDecoderClient::DecodedImage& image) -> ErrorOr<void> {
            decoded(request, image);
            return {};
        },
        [this, request](Error& error) {
            fail(request, ByteString::formatted("{}", error));
        });
}

void ImageDecoding::decoded(u32 request, ImageDecoderClient::DecodedImage& image)
{
    Vector<NonnullRefPtr<Gfx::Bitmap>> frames;
    Vector<u32> durations;
    for (auto const& frame : image.frames) {
        frames.append(frame.bitmap);
        durations.append(frame.duration);
    }
    if (image.session_id == 0 || image.frame_count <= frames.size()) {
        if (image.session_id != 0 && m_client)
            m_client->stop_animation_decode(image.session_id);
        send(request, image.loop_count, durations, frames);
        return;
    }
    // For streamed animations, check limits before requesting the remaining frames.
    if (image.frame_count > max_frames || (!frames.is_empty() && too_large(frames.first()->size(), image.frame_count))) {
        if (m_client)
            m_client->stop_animation_decode(image.session_id);
        fail(request, ByteString::formatted("animation has {} frames, exceeding the size limit", image.frame_count));
        return;
    }
    auto first_missing = static_cast<u32>(frames.size());
    auto missing = image.frame_count - first_missing;
    m_animations.set(image.session_id, { request, image.loop_count, move(image.all_durations), move(frames) });
    if (m_client)
        m_client->request_animation_frames(image.session_id, first_missing, missing);
}

void ImageDecoding::animation_frames(i64 session, Vector<NonnullRefPtr<Gfx::Bitmap>> bitmaps)
{
    // The decoder responds once with either all remaining frames or the valid prefix before the
    // first corrupt frame; deliver whatever decoded successfully.
    auto done = m_animations.take(session);
    if (!done.has_value())
        return;
    if (m_client)
        m_client->stop_animation_decode(session);
    done->frames.extend(move(bitmaps));
    if (done->frames.size() < done->durations.size()) {
        warnln("tgk-ladybird-host: only decoded {} of {} animation frames", done->frames.size(), done->durations.size());
        done->durations.shrink(done->frames.size());
    }
    done->frames.shrink(done->durations.size());
    send(done->request, done->loops, done->durations, done->frames);
}

void ImageDecoding::send(u32 request, u32 loops, Vector<u32> const& durations, Vector<NonnullRefPtr<Gfx::Bitmap>> const& frames)
{
    if (frames.is_empty() || durations.size() != frames.size()) {
        fail(request, "decoder returned no frames"sv);
        return;
    }
    auto size = frames.first()->size();
    for (auto const& frame : frames) {
        if (frame->size() != size) {
            fail(request, "animation frames have inconsistent dimensions"sv);
            return;
        }
    }
    if (size.is_empty() || too_large(size, frames.size())) {
        fail(request, ByteString::formatted("{} frames of {} exceed the size limit", frames.size(), size));
        return;
    }

    TgkProtocol::ImageDecoded header;
    header.request = request;
    header.size = { static_cast<u32>(size.width()), static_cast<u32>(size.height()) };
    header.alpha = alpha_of(*frames.first());
    header.loops = loops;
    header.durations = durations;
    // Stream chunks lazily as the channel drains to avoid buffering the entire encoded image at once.
    m_transmissions.append({ move(header), frames });
    pump();
}

void ImageDecoding::pump()
{
    auto& data = m_chunk;
    while (!m_transmissions.is_empty() && !m_channel.backed_up()) {
        auto& transmission = m_transmissions.first();
        if (!transmission.started) {
            transmission.started = true;
            m_channel.send(transmission.header);
            continue;
        }
        auto const& frame = *transmission.frames[transmission.frame];
        auto size = frame.size();
        auto const row_bytes = static_cast<size_t>(size.width()) * 4;
        auto const rows_per_chunk = max(static_cast<size_t>(1), chunk_size / row_bytes);
        auto rows = min(rows_per_chunk, static_cast<size_t>(size.height()) - transmission.row);
        data.request = transmission.header.request;
        data.frame = static_cast<u32>(transmission.frame);
        data.offset = transmission.row * row_bytes;
        if (data.pixels.try_resize(rows * row_bytes).is_error()) {
            fail(transmission.header.request, "out of memory while sending decoded image"sv);
            m_transmissions.take_first();
            continue;
        }
        Gfx::IntRect rect { 0, static_cast<int>(transmission.row), size.width(), static_cast<int>(rows) };
        copy_bgra(frame, rect, data.pixels.data(), row_bytes);
        m_channel.send(data);
        transmission.row += rows;
        if (transmission.row >= static_cast<size_t>(size.height())) {
            transmission.row = 0;
            if (++transmission.frame == transmission.frames.size())
                m_transmissions.take_first();
        }
    }
    if (m_transmissions.is_empty())
        data.pixels.clear();
}

void ImageDecoding::fail(u32 request, StringView reason)
{
    TgkProtocol::DecodeFailed failed;
    failed.request = request;
    failed.reason = String::from_utf8_with_replacement_character(reason);
    m_channel.send(failed);
}

}
