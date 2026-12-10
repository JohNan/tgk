/*
 * SPDX-License-Identifier: MIT
 */

#include <AK/Format.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>

#include "Channel.h"

namespace TgkHost {

static constexpr size_t read_size = 256 * KiB;

ErrorOr<NonnullOwnPtr<Channel>> Channel::create(int fd)
{
    return adopt_own(*new Channel(fd));
}

Channel::Channel(int fd)
    : m_fd(fd)
{
}

Channel::~Channel()
{
    ::close(m_fd);
}

void Channel::start()
{
    int flags = fcntl(m_fd, F_GETFL);
    if (flags < 0 || fcntl(m_fd, F_SETFL, flags | O_NONBLOCK) < 0) {
        close("failed to set control socket non-blocking"sv);
        return;
    }
    m_read_notifier = Core::Notifier::construct(m_fd, Core::Notifier::Type::Read);
    m_read_notifier->on_activation = [this] { read_available(); };
    m_write_notifier = Core::Notifier::construct(m_fd, Core::Notifier::Type::Write);
    // Keep the write notifier enabled while `m_backlogged` is true so `on_drained` always fires
    // from the event loop rather than re-entrantly inside `send()`.
    m_write_notifier->on_activation = [this] {
        flush();
        if (m_closed || !m_backlogged || backed_up())
            return;
        m_backlogged = false;
        if (queued() == 0)
            m_write_notifier->set_enabled(false);
        if (on_drained)
            on_drained();
    };
    m_write_notifier->set_enabled(queued() > 0 || m_backlogged);
}

void Channel::read_available()
{
    while (!m_closed) {
        auto start = m_input.size();
        if (m_input.try_resize(start + read_size).is_error()) {
            close("out of memory"sv);
            return;
        }
        auto count = ::read(m_fd, m_input.data() + start, read_size);
        if (count < 0) {
            m_input.resize(start);
            if (errno == EINTR)
                continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK)
                break;
            close("failed to read from control socket"sv);
            return;
        }
        m_input.resize(start + static_cast<size_t>(count));
        if (count == 0) {
            close("control socket closed by tgk"sv);
            return;
        }
        if (static_cast<size_t>(count) < read_size)
            break;
    }
    dispatch();
}

void Channel::dispatch()
{
    size_t offset = 0;
    while (!m_closed && m_input.size() - offset >= TgkProtocol::header_length) {
        auto header = TgkProtocol::parse_header(m_input.bytes().slice(offset, TgkProtocol::header_length));
        if (header.is_error()) {
            close("invalid message length from tgk"sv);
            return;
        }
        auto end = offset + TgkProtocol::header_length + header.value().length;
        if (end > m_input.size())
            break;
        // tgk only connects to hosts with minor >= its own, so every incoming code must be known.
        auto message = TgkProtocol::decode_to_host(header.value().code, m_input.bytes().slice(offset + TgkProtocol::header_length, header.value().length));
        offset = end;
        if (message.is_error()) {
            warnln("tgk-ladybird-host: invalid message {:#06x} from tgk: {}", header.value().code, message.error());
            close("invalid message from tgk"sv);
            return;
        }
        if (on_message)
            on_message(message.release_value());
    }
    if (offset > 0) {
        auto rest = m_input.size() - offset;
        __builtin_memmove(m_input.data(), m_input.data() + offset, rest);
        m_input.resize(rest);
    }
}

void Channel::flush()
{
    while (!m_closed && m_written < m_output.size()) {
        auto written = ::write(m_fd, m_output.data() + m_written, m_output.size() - m_written);
        if (written < 0) {
            if (errno == EINTR)
                continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                compact();
                if (m_write_notifier)
                    m_write_notifier->set_enabled(true);
                return;
            }
            close("failed to write to control socket"sv);
            return;
        }
        m_written += static_cast<size_t>(written);
    }
    m_output.clear();
    m_written = 0;
    if (m_write_notifier)
        m_write_notifier->set_enabled(m_backlogged);
}

// Reclaim written prefix once at least half the buffer is consumed, keeping memory bounded to 2x
// the unread queue with amortized O(1) copies per byte.
void Channel::compact()
{
    if (m_written * 2 < m_output.size())
        return;
    auto rest = m_output.size() - m_written;
    __builtin_memmove(m_output.data(), m_output.data() + m_written, rest);
    m_output.resize(rest);
    m_written = 0;
}

void Channel::close(StringView reason)
{
    if (m_closed)
        return;
    m_closed = true;
    if (m_read_notifier)
        m_read_notifier->set_enabled(false);
    if (m_write_notifier)
        m_write_notifier->set_enabled(false);
    if (on_close)
        on_close(reason);
}

}
