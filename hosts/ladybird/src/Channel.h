/*
 * Control socket I/O integrated with Ladybird's event loop: reads incoming protocol messages from
 * tgk and buffers outgoing messages with backpressure tracking.
 *
 * SPDX-License-Identifier: MIT
 */

#pragma once

#include <AK/ByteBuffer.h>
#include <AK/Function.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/StringView.h>
#include <LibCore/Notifier.h>

#include "Protocol.h"

namespace TgkHost {

class Channel {
    AK_MAKE_NONCOPYABLE(Channel);
    AK_MAKE_NONMOVABLE(Channel);

public:
    AK_ALLOC_WITH_KMALLOC;

    static ErrorOr<NonnullOwnPtr<Channel>> create(int fd);
    ~Channel();

    template<typename Message>
    void send(Message const& message)
    {
        if (m_closed)
            return;
        if (auto result = TgkProtocol::encode_message(m_output, message); result.is_error()) {
            warnln("tgk-ladybird-host: failed to encode {}: {}", Message::name, result.error());
            return;
        }
        if (backed_up())
            m_backlogged = true;
        flush();
    }

    // Begins non-blocking reads and writes on the control socket.
    void start();

    size_t queued() const { return m_output.size() - m_written; }

    // True once queued outgoing data exceeds `backlog_limit`; callers should drop or coalesce
    // non-essential page events until `on_drained` fires.
    bool backed_up() const { return queued() > backlog_limit; }

    Function<void(TgkProtocol::ToHost)> on_message;
    Function<void(StringView reason)> on_close;
    // Fires from the event loop once a previously backed-up queue drains back below `backlog_limit`.
    Function<void()> on_drained;

private:
    static constexpr size_t backlog_limit = 1 * MiB;

    explicit Channel(int fd);

    void read_available();
    void dispatch();
    void flush();
    void compact();
    void close(StringView reason);

    int m_fd { -1 };
    RefPtr<Core::Notifier> m_read_notifier;
    RefPtr<Core::Notifier> m_write_notifier;
    ByteBuffer m_input;
    ByteBuffer m_output;
    size_t m_written { 0 };
    bool m_backlogged { false };
    bool m_closed { false };
};

}
