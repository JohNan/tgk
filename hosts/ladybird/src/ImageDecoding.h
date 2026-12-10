/*
 * Sandboxed image decoding via Ladybird's ImageDecoder service, streaming decoded BGRA frames
 * back to tgk in bounded chunks.
 *
 * SPDX-License-Identifier: MIT
 */

#pragma once

#include <AK/ByteBuffer.h>
#include <AK/HashMap.h>
#include <AK/NonnullRefPtr.h>
#include <AK/Vector.h>
#include <LibGfx/Bitmap.h>
#include <LibImageDecoderClient/Client.h>

#include "Channel.h"

namespace TgkHost {

class ImageDecoding {
    AK_MAKE_NONCOPYABLE(ImageDecoding);
    AK_MAKE_NONMOVABLE(ImageDecoding);

public:
    explicit ImageDecoding(Channel&);

    void decode(u32 request, ByteBuffer const& bytes);

    // Streams queued decoded image chunks while the control channel is not backed up.
    void pump();

private:
    struct Animation {
        u32 request { 0 };
        u32 loops { 0 };
        Vector<u32> durations;
        Vector<NonnullRefPtr<Gfx::Bitmap>> frames;
    };

    struct Transmission {
        TgkProtocol::ImageDecoded header;
        Vector<NonnullRefPtr<Gfx::Bitmap>> frames;
        bool started { false };
        size_t frame { 0 };
        size_t row { 0 };
    };

    ErrorOr<NonnullRefPtr<ImageDecoderClient::Client>> client();
    void decoded(u32 request, ImageDecoderClient::DecodedImage&);
    void animation_frames(i64 session, Vector<NonnullRefPtr<Gfx::Bitmap>>);
    void send(u32 request, u32 loops, Vector<u32> const& durations, Vector<NonnullRefPtr<Gfx::Bitmap>> const& frames);
    void fail(u32 request, StringView reason);

    Channel& m_channel;
    RefPtr<ImageDecoderClient::Client> m_client;
    HashMap<i64, Animation> m_animations;
    Vector<Transmission> m_transmissions;
    // Reused scratch buffer for outgoing `ImageData` chunks.
    TgkProtocol::ImageData m_chunk;
};

}
