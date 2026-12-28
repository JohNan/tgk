/*
 * Session coordinator for tgk-ladybird-host: executes commands from tgk (view creation,
 * navigation, resizing, input, screenshots, image decoding) and forwards page events back.
 *
 * SPDX-License-Identifier: MIT
 */

#pragma once

#include <AK/Function.h>
#include <AK/JsonValue.h>
#include <AK/OwnPtr.h>
#include <AK/RefCounted.h>
#include <AK/StringBuilder.h>
#include <LibCore/AnonymousBuffer.h>
#include <LibWebCommon/Page/InputEvent.h>
#include <LibWebCommon/WebView/ConsoleOutput.h>

#include "Channel.h"
#include "FrameRing.h"
#include "HostView.h"
#include "ImageDecoding.h"

namespace TgkHost {

// Tracks in-flight pointer/wheel/key events so queued pastes wait until earlier input completes.
struct UnhandledInput : public RefCounted<UnhandledInput> {
    size_t count { 0 };
    Function<void()> on_handled;
};

struct Screenshot {
    u64 request { 0 };
    Gfx::ShareableBitmap bitmap;
};

class Host {
    AK_MAKE_NONCOPYABLE(Host);
    AK_MAKE_NONMOVABLE(Host);

public:
    Host(Channel&, Core::AnonymousBuffer theme);
    ~Host();

    void handle(TgkProtocol::ToHost);

private:
    void init(TgkProtocol::Init&);
    void forward_requests();
    void resize(TgkProtocol::Resize const&);
    void mouse_input(TgkProtocol::MouseInput const&);
    void wheel_input(TgkProtocol::WheelInput const&);
    void key_input(TgkProtocol::KeyInput const&);
    void close_dialog(TgkProtocol::CloseDialog const&);
    void report_selection();
    void send_input(Web::InputEvent);
    void enqueue(Web::InputEvent);
    void paste(String text);
    void send_waiting();
    bool map_ring(TgkProtocol::Ring const&);
    void update_visibility();
    void update_history();
    void send_frame();
    void take_screenshot(u64 request);
    void send_screenshots();
    void drop_screenshots();
    void console(WebView::ConsoleOutput const&);
    bool bridge_part(Vector<JsonValue> const& arguments);

    // Flushes any coalesced events if the channel is no longer backed up, then returns whether it
    // is safe to send immediately.
    bool reading();

    // Sends state-update messages (like title or URL), coalescing to only the latest per type
    // while the control channel is backed up.
    template<typename Message>
    void send_latest(Message message)
    {
        m_kept.remove_all_matching([](auto const& kept) { return kept.template has<Message>(); });
        if (!reading()) {
            m_kept.append(move(message));
            return;
        }
        m_channel.send(message);
    }

    // Sends a page event immediately, or drops and counts it while the channel is backed up so a
    // noisy page cannot grow host memory unboundedly.
    template<typename Message>
    bool send_or_drop(Message const& message, size_t& dropped)
    {
        if (!reading()) {
            ++dropped;
            return false;
        }
        m_channel.send(message);
        return true;
    }

    void send_kept();

    Channel& m_channel;
    Core::AnonymousBuffer m_theme;
    // Ref-counted so in-flight input events can outlive HostView teardown safely.
    NonnullRefPtr<UnhandledInput> m_unhandled;
    OwnPtr<HostView> m_view;
    OwnPtr<FrameRing> m_ring;
    ImageDecoding m_images;
    String m_bridge;
    StringBuilder m_message;
    bool m_message_too_long { false };
    size_t m_dropped_console { 0 };
    size_t m_dropped_events { 0 };
    using Kept = Variant<TgkProtocol::LoadStarted, TgkProtocol::LoadFinished, TgkProtocol::LoadingChanged, TgkProtocol::HistoryChanged, TgkProtocol::UrlChanged, TgkProtocol::TitleChanged, TgkProtocol::CursorChanged, TgkProtocol::TooltipChanged, TgkProtocol::LinkHovered, TgkProtocol::PageMessage>;
    Vector<Kept> m_kept;
    // Number of pending `Evaluate` replies owed to tgk; these bypass backpressure dropping while
    // unsolicited page-originated `reply` messages do not.
    size_t m_replies_owed { 0 };
    Optional<TgkProtocol::DialogKind> m_dialog;
    // Ladybird's ID for the last menu sent to tgk, answered by `CloseMenu`.
    u64 m_menu_request { 0 };
    // True after a navigation request until its `on_load_start` fires, so an earlier load (such as
    // the initial blank document) finishing in between is ignored.
    bool m_awaiting_load { true };
    bool m_visible { true };
    bool m_can_go_back { false };
    bool m_can_go_forward { false };
    // False until the first tgk-requested navigation commits, preventing frames or screenshots of
    // Ladybird's initial blank document from flashing.
    bool m_has_document { false };
    // Queue preserving relative order between pending pastes and subsequent input events.
    Vector<Variant<String, Web::InputEvent>> m_waiting;
    Vector<u64> m_screenshot_requests;
    Vector<Screenshot> m_screenshots;
};

}
