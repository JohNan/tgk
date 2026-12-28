/*
 * SPDX-License-Identifier: MIT
 */

#include <AK/Format.h>
#include <AK/Utf8View.h>
#include <LibCore/EventLoop.h>
#include <LibCore/Promise.h>
#include <LibGfx/Cursor.h>
#include <LibURL/Parser.h>
#include <LibWebCommon/HTML/ColorPickerUpdateState.h>
#include <LibWebCommon/HTML/SelectItem.h>
#include <LibWebCommon/Page/InputEvent.h>

#include "Host.h"
#include "LadybirdValues.h"

namespace TgkHost {

static constexpr auto bridge_marker = "\x01tgk"sv;
static constexpr size_t max_message_length = 16 * MiB;
static constexpr size_t max_console_text = 4 * KiB;
static constexpr u32 max_ring_slots = 16;

// Attached to each queued input event so we know when the page finishes handling it.
// Ladybird queues pointer and key events sequentially, whereas `paste()` runs immediately and
// would otherwise overtake an earlier click that focuses an input field.
struct Unhandled final : public Web::BrowserInputData {
    explicit Unhandled(NonnullRefPtr<UnhandledInput> input)
        : m_input(move(input))
    {
        ++m_input->count;
    }

    ~Unhandled() override
    {
        if (--m_input->count > 0)
            return;
        Core::deferred_invoke([input = m_input] {
            if (input->count == 0 && input->on_handled)
                input->on_handled();
        });
    }

    NonnullRefPtr<UnhandledInput> m_input;
};

static Web::CSS::PreferredColorScheme to_preferred(TgkProtocol::ColorScheme scheme)
{
    switch (scheme) {
    case TgkProtocol::ColorScheme::Light:
        return Web::CSS::PreferredColorScheme::Light;
    case TgkProtocol::ColorScheme::Dark:
        return Web::CSS::PreferredColorScheme::Dark;
    }
    VERIFY_NOT_REACHED();
}

static double sane_ratio(double ratio)
{
    return ratio > 0 && ratio <= 16 ? ratio : 1;
}

// Keep a few extra bytes past `max_console_text` so `limited()` can tell whether truncation occurred.
static StringView start_of(StringView text)
{
    return text.substring_view(0, min(text.length(), max_console_text + 4));
}

// Truncates `text` to at most `limit` bytes on a UTF-8 boundary and replaces lone surrogates with U+FFFD.
static String limited(StringView text, size_t limit)
{
    if (text.length() <= limit)
        return String::from_wtf8_with_replacement_character(text);
    size_t end = 0;
    Utf8View view { text };
    for (auto it = view.begin(); it != view.end(); ++it) {
        auto next = view.byte_offset_of(it) + it.underlying_code_point_length_in_bytes();
        if (next > limit)
            break;
        end = next;
    }
    return String::from_wtf8_with_replacement_character(ByteString::formatted("{}…", text.substring_view(0, end)));
}

static TgkProtocol::ConsoleLevel level_of(WebView::ConsoleLogLevel level)
{
    switch (level) {
    case WebView::ConsoleLogLevel::Debug:
    case WebView::ConsoleLogLevel::Trace:
        return TgkProtocol::ConsoleLevel::Debug;
    case WebView::ConsoleLogLevel::Warn:
        return TgkProtocol::ConsoleLevel::Warning;
    case WebView::ConsoleLogLevel::Assert:
    case WebView::ConsoleLogLevel::Error:
        return TgkProtocol::ConsoleLevel::Error;
    default:
        return TgkProtocol::ConsoleLevel::Info;
    }
}

Host::Host(Channel& channel, Core::AnonymousBuffer theme)
    : m_channel(channel)
    , m_theme(move(theme))
    , m_unhandled(adopt_ref(*new UnhandledInput))
    , m_images(channel)
{
    m_unhandled->on_handled = [this] { send_waiting(); };
    m_channel.on_drained = [this] {
        send_kept();
        m_images.pump();
    };
}

Host::~Host()
{
    m_unhandled->on_handled = nullptr;
    m_channel.on_drained = nullptr;
}

bool Host::reading()
{
    if (m_channel.backed_up())
        return false;
    send_kept();
    return !m_channel.backed_up();
}

void Host::send_kept()
{
    if (m_dropped_console > 0 || m_dropped_events > 0) {
        auto text = MUST(String::formatted("tgk fell behind: dropped {} console messages and {} page events", m_dropped_console, m_dropped_events));
        m_dropped_console = 0;
        m_dropped_events = 0;
        m_channel.send(TgkProtocol::Console { TgkProtocol::ConsoleLevel::Warning, move(text) });
    }
    while (!m_kept.is_empty() && !m_channel.backed_up())
        m_kept.take_first().visit([this](auto const& message) { m_channel.send(message); });
}

void Host::handle(TgkProtocol::ToHost message)
{
    message.visit(
        [&](TgkProtocol::Init& init) { this->init(init); },
        [&](TgkProtocol::Navigate const& navigate) {
            auto url = URL::Parser::basic_parse(navigate.url);
            if (!m_view || !url.has_value()) {
                warnln("tgk-ladybird-host: cannot navigate to {}", navigate.url);
                // Surface the invalid URL as a console error so callers waiting on load see why it failed.
                auto text = String::formatted("cannot load {}: invalid URL", navigate.url);
                m_channel.send(TgkProtocol::Console { TgkProtocol::ConsoleLevel::Error, text.is_error() ? "cannot load page: invalid URL"_string : text.release_value() });
                return;
            }
            m_awaiting_load = true;
            m_view->load_from_browser_ui(*url);
        },
        [&](TgkProtocol::Resize const& resize) { this->resize(resize); },
        [&](TgkProtocol::SetColorScheme const& scheme) {
            if (m_view)
                m_view->set_color_scheme(to_preferred(scheme.color_scheme));
        },
        [&](TgkProtocol::SetActivity const& activity) {
            if (!m_view)
                return;
            m_visible = activity.visible;
            update_visibility();
            m_view->set_has_system_focus(activity.focused);
        },
        [&](TgkProtocol::SetMaxFps const& fps) {
            if (m_view)
                m_view->set_max_fps(fps.max_fps);
        },
        [&](TgkProtocol::RunScript const& script) {
            if (m_view)
                m_view->run_javascript(script.source);
        },
        [&](TgkProtocol::Evaluate const& evaluate) {
            if (!m_view)
                return;
            ++m_replies_owed;
            m_view->run_javascript(evaluate.source);
        },
        [&](TgkProtocol::ReleaseSlot const& release) {
            if (!m_ring || release.generation != m_ring->generation())
                return;
            if (!m_ring->release(release.slot))
                warnln("tgk-ladybird-host: released unused slot {}", release.slot);
            // Prioritize pending one-shot screenshots over live frames since callers actively block on them.
            send_screenshots();
            send_frame();
        },
        [&](TgkProtocol::RequestFullFrame const&) {
            if (!m_ring)
                return;
            m_ring->damage_all();
            send_frame();
        },
        [&](TgkProtocol::DecodeImage const& decode) { m_images.decode(decode.request, decode.bytes); },
        [&](TgkProtocol::Shutdown const&) { Core::EventLoop::current().quit(0); },
        [&](TgkProtocol::LoadHtml const& load) {
            if (m_view) {
                m_awaiting_load = true;
                m_view->load_html(load.html);
            }
        },
        [&](TgkProtocol::MouseInput const& input) { mouse_input(input); },
        [&](TgkProtocol::WheelInput const& input) { wheel_input(input); },
        [&](TgkProtocol::KeyInput const& input) { key_input(input); },
        [&](TgkProtocol::Paste& paste) { this->paste(move(paste.text)); },
        [&](TgkProtocol::CloseDialog const& close) { close_dialog(close); },
        [&](TgkProtocol::CloseMenu const& close) {
            if (m_view)
                m_view->select_dropdown_closed(m_menu_request, close.item);
        },
        [&](TgkProtocol::ReportSelection const&) { report_selection(); },
        [&](TgkProtocol::Reload const&) {
            if (m_view) {
                m_awaiting_load = true;
                m_view->reload();
            }
        },
        [&](TgkProtocol::Traverse const& traverse) {
            if (m_view)
                m_view->traverse_the_history_by_delta(traverse.delta);
        },
        [&](TgkProtocol::SetZoom const& zoom) {
            if (m_view && zoom.level > 0)
                m_view->set_page_zoom(zoom.level);
        },
        [&](TgkProtocol::TakeScreenshot const& take) { take_screenshot(take.request); },
        [&](TgkProtocol::Stop const&) {
            if (m_view)
                m_view->stop_loading();
        });
}

void Host::mouse_input(TgkProtocol::MouseInput const& input)
{
    if (!m_view)
        return;
    Web::MouseEvent event {};
    switch (input.kind) {
    case TgkProtocol::MouseEventType::Down:
        event.type = Web::MouseEvent::Type::MouseDown;
        break;
    case TgkProtocol::MouseEventType::Up:
        event.type = Web::MouseEvent::Type::MouseUp;
        break;
    case TgkProtocol::MouseEventType::Move:
        event.type = Web::MouseEvent::Type::MouseMove;
        break;
    case TgkProtocol::MouseEventType::Leave:
        event.type = Web::MouseEvent::Type::MouseLeave;
        break;
    }
    // Enum values match Ladybird's directly (verified at compile time by LadybirdValues.h).
    event.position = { static_cast<int>(input.x), static_cast<int>(input.y) };
    event.screen_position = event.position;
    event.button = static_cast<Web::UIEvents::MouseButton>(input.button);
    event.buttons = static_cast<Web::UIEvents::MouseButton>(input.buttons);
    event.modifiers = static_cast<Web::UIEvents::KeyModifier>(input.modifiers);
    event.click_count = static_cast<int>(input.clicks);
    send_input(move(event));
}

void Host::wheel_input(TgkProtocol::WheelInput const& input)
{
    if (!m_view)
        return;
    Web::MouseEvent event {};
    event.type = Web::MouseEvent::Type::MouseWheel;
    event.position = { static_cast<int>(input.x), static_cast<int>(input.y) };
    event.screen_position = event.position;
    event.modifiers = static_cast<Web::UIEvents::KeyModifier>(input.modifiers);
    // Use precise pixel deltas so smooth terminal scroll reports map cleanly onto page scrolling.
    event.wheel_delta_precision = Web::WheelDeltaPrecision::Precise;
    event.wheel_delta_x = input.delta_x;
    event.wheel_delta_y = input.delta_y;
    event.wheel_tick_120ths_x = Web::wheel_tick_120ths_from_pixel_delta(input.delta_x, event.wheel_delta_precision);
    event.wheel_tick_120ths_y = Web::wheel_tick_120ths_from_pixel_delta(input.delta_y, event.wheel_delta_precision);
    send_input(move(event));
}

void Host::key_input(TgkProtocol::KeyInput const& input)
{
    if (!m_view)
        return;
    Web::KeyEvent event {};
    event.type = input.kind == TgkProtocol::KeyEventType::Down ? Web::KeyEvent::Type::KeyDown : Web::KeyEvent::Type::KeyUp;
    event.key = static_cast<Web::UIEvents::KeyCode>(input.key);
    event.modifiers = static_cast<Web::UIEvents::KeyModifier>(input.modifiers);
    event.code_point = input.code_point;
    event.repeat = input.repeat;
    event.should_insert_text = input.insert_text;
    send_input(move(event));
}

void Host::send_input(Web::InputEvent event)
{
    if (!m_waiting.is_empty()) {
        m_waiting.append(move(event));
        return;
    }
    enqueue(move(event));
}

void Host::enqueue(Web::InputEvent event)
{
    if (auto* key = event.get_pointer<Web::KeyEvent>())
        key->browser_data = make<Unhandled>(m_unhandled);
    else if (auto* mouse = event.get_pointer<Web::MouseEvent>())
        mouse->browser_data = make<Unhandled>(m_unhandled);
    m_view->enqueue_input_event(move(event));
}

void Host::paste(String text)
{
    m_waiting.append(move(text));
    send_waiting();
}

void Host::send_waiting()
{
    if (!m_view) {
        m_waiting.clear();
        return;
    }
    while (!m_waiting.is_empty()) {
        if (m_waiting.first().has<String>()) {
            // Wait until all earlier input events have been processed; `Unhandled::~Unhandled` will resume us.
            if (m_unhandled->count > 0)
                return;
            auto waiting = m_waiting.take_first();
            m_view->paste(waiting.get<String>());
        } else {
            auto waiting = m_waiting.take_first();
            enqueue(move(waiting.get<Web::InputEvent>()));
        }
    }
}

void Host::close_dialog(TgkProtocol::CloseDialog const& close)
{
    if (!m_view || !m_dialog.has_value())
        return;
    switch (m_dialog.release_value()) {
    case TgkProtocol::DialogKind::Alert:
        m_view->alert_closed();
        break;
    case TgkProtocol::DialogKind::Confirm:
        m_view->confirm_closed(close.text.has_value());
        break;
    case TgkProtocol::DialogKind::Prompt:
        if (close.text.has_value())
            m_view->prompt_closed(Utf16String::from_utf8(*close.text));
        else
            m_view->prompt_closed({});
        break;
    }
}

void Host::report_selection()
{
    if (!m_view) {
        m_channel.send(TgkProtocol::SelectionReported { {} });
        return;
    }
    m_view->selected_text()
        ->when_resolved([this](ByteString& text) {
            m_channel.send(TgkProtocol::SelectionReported { String::from_wtf8_with_replacement_character(text) });
        })
        .when_rejected([this](auto&) {
            m_channel.send(TgkProtocol::SelectionReported { {} });
        });
}

void Host::init(TgkProtocol::Init& init)
{
    if (m_view) {
        warnln("tgk-ladybird-host: ignoring duplicate Init (view already exists)");
        return;
    }
    if (!map_ring(init.ring))
        return;
    m_bridge = move(init.bridge);
    Web::DevicePixelSize size { init.viewport.width, init.viewport.height };
    auto view = HostView::create(m_theme, size, sane_ratio(init.device_pixel_ratio), to_preferred(init.color_scheme));
    if (view.is_error()) {
        warnln("tgk-ladybird-host: failed to create view: {}", view.error());
        Core::EventLoop::current().quit(1);
        return;
    }
    m_view = view.release_value();
    m_view->set_max_fps(init.max_fps);

    m_view->on_present = [this](Gfx::IntRect damage, Gfx::IntSize size) {
        m_ring->add_damage(damage, size);
        send_frame();
    };
    // The initial blank document does not trigger a top-level navigation commit, so the first
    // commit here is guaranteed to be a page requested by tgk.
    m_view->on_top_level_navigation_commit = [this] {
        if (m_has_document)
            return;
        m_has_document = true;
        update_visibility();
    };
    m_view->on_load_start = [this] {
        m_awaiting_load = false;
        send_latest(TgkProtocol::LoadStarted { m_view->url().serialize() });
    };
    m_view->on_loading_state_change = [this](bool loading) {
        send_latest(TgkProtocol::LoadingChanged { loading });
    };
    m_view->on_state_change = [this] { update_history(); };
    m_view->on_load_finish = [this](URL::URL const& url) {
        // Ignore stale load completions (such as the initial blank document) before our requested load starts.
        if (m_awaiting_load)
            return;
        send_latest(TgkProtocol::LoadFinished { url.serialize() });
        if (!m_bridge.is_empty())
            m_view->run_javascript(m_bridge);
    };
    m_view->on_title_change = [this](Utf16String const& title) {
        send_latest(TgkProtocol::TitleChanged { title.to_well_formed_utf8() });
    };
    m_view->on_url_change = [this](URL::URL const& url) {
        send_latest(TgkProtocol::UrlChanged { url.serialize() });
    };
    m_view->on_console_message = [this](WebView::ConsoleOutput output) { console(output); };
    m_view->on_screenshot = [this](Gfx::ShareableBitmap const& screenshot) {
        if (m_screenshot_requests.is_empty()) {
            warnln("tgk-ladybird-host: received unexpected screenshot with no pending request");
            return;
        }
        m_screenshots.append({ m_screenshot_requests.take_first(), screenshot });
        send_screenshots();
    };
    forward_requests();
    m_view->on_web_content_crashed = [this](auto reason) {
        auto text = [&] {
            switch (reason) {
            case WebView::ViewImplementation::WebContentCrashReason::ProcessCrash:
                return "web content process crashed"_string;
            case WebView::ViewImplementation::WebContentCrashReason::RejectedIPC:
                return "web content process sent an invalid IPC message"_string;
            case WebView::ViewImplementation::WebContentCrashReason::ExceededMemoryLimit:
                return "web content process exceeded its memory limit"_string;
            }
            VERIFY_NOT_REACHED();
        }();
        m_channel.send(TgkProtocol::Crashed { move(text) });
        drop_screenshots();
    };
    m_channel.send(TgkProtocol::RingMapped { m_ring->generation() });
    // Sync initial loading state because tgk assumes idle until told otherwise.
    if (m_view->is_loading())
        send_latest(TgkProtocol::LoadingChanged { true });
}

void Host::update_history()
{
    auto back = m_view->can_navigate_back();
    auto forward = m_view->can_navigate_forward();
    if (back == m_can_go_back && forward == m_can_go_forward)
        return;
    m_can_go_back = back;
    m_can_go_forward = forward;
    send_latest(TgkProtocol::HistoryChanged { back, forward });
}

void Host::forward_requests()
{
    m_view->on_cursor_change = [this](Gfx::Cursor const& cursor) {
        // Fall back to the standard arrow for custom image cursors since terminals cannot render them.
        auto standard = cursor.visit(
            [](Gfx::StandardCursor standard) { return standard; },
            [](Gfx::ImageCursor const&) { return Gfx::StandardCursor::Arrow; });
        send_latest(TgkProtocol::CursorChanged { static_cast<u8>(to_underlying(standard)) });
    };
    m_view->on_enter_tooltip_area = [this](ByteString const& text) {
        send_latest(TgkProtocol::TooltipChanged { String::from_wtf8_with_replacement_character(text) });
    };
    m_view->on_leave_tooltip_area = [this] {
        send_latest(TgkProtocol::TooltipChanged {});
    };
    m_view->on_link_hover = [this](URL::URL const& url) {
        send_latest(TgkProtocol::LinkHovered { url.serialize() });
    };
    m_view->on_link_unhover = [this] {
        send_latest(TgkProtocol::LinkHovered {});
    };

    // Auto-dismiss modal dialogs under backpressure so a spamming page cannot wedge or OOM the host.
    auto ask = [this](TgkProtocol::DialogKind kind, Utf16String const& message, Utf16String const& default_) {
        m_dialog = kind;
        if (!send_or_drop(TgkProtocol::DialogRequested { kind, message.to_well_formed_utf8(), default_.to_well_formed_utf8() }, m_dropped_events))
            close_dialog({});
    };
    m_view->on_request_alert = [ask](Utf16String const& message) { ask(TgkProtocol::DialogKind::Alert, message, {}); };
    m_view->on_request_confirm = [ask](Utf16String const& message) { ask(TgkProtocol::DialogKind::Confirm, message, {}); };
    m_view->on_request_prompt = [ask](Utf16String const& message, Utf16String const& default_) {
        ask(TgkProtocol::DialogKind::Prompt, message, default_);
    };
    // Always allow navigation away; tgk has no persistent tabs to protect with beforeunload prompts.
    m_view->on_request_before_unload = [](String const&, Function<void(bool)> on_complete) { on_complete(true); };

    m_view->on_request_select_dropdown = [this](u64 request, Gfx::IntRect select, float, Vector<Web::HTML::SelectItem> items) {
        // tgk's menus take the keyboard, so showing <datalist> suggestions would interrupt typing.
        if (!items.is_empty() && items.first().has<Web::HTML::DataListSuggestion>()) {
            m_view->select_dropdown_closed(request, {});
            return;
        }
        // Keep the open menu when the page changes its options, because tgk reports a replaced menu as closed.
        if (request == m_menu_request)
            return;
        m_menu_request = request;
        TgkProtocol::MenuRequested menu;
        menu.x = select.left();
        menu.y = select.bottom();
        menu.min_width = static_cast<u32>(max(select.width(), 0));
        auto choice = [](Web::HTML::SelectItemOption const& option, bool grouped) {
            return TgkProtocol::MenuItem { TgkProtocol::MenuItemKind::Choice, option.id, option.label.to_well_formed_utf8(), option.selected, option.disabled, grouped };
        };
        for (auto const& item : items) {
            item.visit(
                [&](Web::HTML::SelectItemOption const& option) { menu.items.append(choice(option, false)); },
                [&](Web::HTML::SelectItemOptionGroup const& group) {
                    menu.items.append({ TgkProtocol::MenuItemKind::Group, 0, group.label.to_well_formed_utf8(), false, false, false });
                    for (auto const& option : group.items)
                        menu.items.append(choice(option, true));
                },
                [&](Web::HTML::SelectItemSeparator const&) {
                    menu.items.append({ TgkProtocol::MenuItemKind::Separator, 0, {}, false, false, false });
                },
                [](Web::HTML::DataListSuggestion const&) {});
        }
        if (!send_or_drop(menu, m_dropped_events))
            m_view->select_dropdown_closed(request, {});
    };

    m_view->on_show_validation_message = [this](Gfx::IntPoint, Utf16String const& message) {
        send_or_drop(TgkProtocol::Notice { message.to_well_formed_utf8() }, m_dropped_events);
    };
    // Immediately cancel native pickers that have no terminal equivalent.
    m_view->on_request_file_picker = [this](u64 picker, auto const&, auto) {
        m_view->file_picker_closed(picker, {});
        send_or_drop(TgkProtocol::Notice { "File picker is not supported"_string }, m_dropped_events);
    };
    m_view->on_request_color_picker = [this](u64 picker, Color current) {
        m_view->color_picker_update(picker, current, Web::HTML::ColorPickerUpdateState::Closed);
        send_or_drop(TgkProtocol::Notice { "Color picker is not supported"_string }, m_dropped_events);
    };
    m_view->on_request_date_picker = [this](u64 picker, auto const&, auto const&, auto const&, auto const&) {
        m_view->date_picker_closed(picker, {});
        send_or_drop(TgkProtocol::Notice { "Date picker is not supported; type the date directly"_string }, m_dropped_events);
    };
    m_view->on_clipboard_write = [this](String text) {
        send_or_drop(TgkProtocol::ClipboardWritten { move(text) }, m_dropped_events);
    };
}

void Host::resize(TgkProtocol::Resize const& resize)
{
    if (!m_view)
        return;
    if (resize.ring.has_value()) {
        if (!map_ring(*resize.ring))
            return;
        m_channel.send(TgkProtocol::RingMapped { m_ring->generation() });
        // Flush any queued screenshots now that the new ring has free slots.
        send_screenshots();
    }
    m_view->resize({ resize.viewport.width, resize.viewport.height }, sane_ratio(resize.device_pixel_ratio));
}

bool Host::map_ring(TgkProtocol::Ring const& ring)
{
    auto mapped = ring.slots <= max_ring_slots
        ? FrameRing::map(ring)
        : ErrorOr<NonnullOwnPtr<FrameRing>> { Error::from_string_literal("frame ring exceeds maximum slot count") };
    if (mapped.is_error()) {
        warnln("tgk-ladybird-host: failed to map frame ring {}: {}", ring.name, mapped.error());
        Core::EventLoop::current().quit(1);
        return false;
    }
    m_ring = mapped.release_value();
    return true;
}

void Host::update_visibility()
{
    auto shown = m_visible && m_has_document;
    m_view->set_system_visibility_state(shown ? Web::HTML::VisibilityState::Visible : Web::HTML::VisibilityState::Hidden);
}

void Host::send_frame()
{
    if (!m_view || !m_ring || !m_has_document)
        return;
    auto const* bitmap = m_view->front_bitmap();
    if (!bitmap)
        return;
    if (auto frame = m_ring->write(*bitmap, m_view->frame_size(*bitmap), m_view->device_pixel_ratio()); frame.has_value())
        m_channel.send(*frame);
}

void Host::take_screenshot(u64 request)
{
    // Refuse screenshots before the first requested navigation commits so we never capture the blank page.
    if (!m_view || !m_has_document) {
        m_channel.send(TgkProtocol::ScreenshotTaken { request, {} });
        return;
    }
    m_screenshot_requests.append(request);
    m_view->take_screenshot();
}

void Host::send_screenshots()
{
    while (!m_screenshots.is_empty()) {
        auto const& screenshot = m_screenshots.first();
        auto const* bitmap = screenshot.bitmap.bitmap();
        Optional<TgkProtocol::Picture> picture;
        if (bitmap && m_ring) {
            auto size = m_view->frame_size(*bitmap);
            if (m_ring->fits(size)) {
                picture = m_ring->write_picture(*bitmap, size, m_view->device_pixel_ratio());
                // All slots are currently leased to tgk; retry when `ReleaseSlot` arrives.
                if (!picture.has_value())
                    return;
            }
        }
        m_channel.send(TgkProtocol::ScreenshotTaken { screenshot.request, move(picture) });
        m_screenshots.take_first();
    }
}

void Host::drop_screenshots()
{
    for (auto request : m_screenshot_requests)
        m_channel.send(TgkProtocol::ScreenshotTaken { request, {} });
    m_screenshot_requests.clear();
}

void Host::console(WebView::ConsoleOutput const& output)
{
    if (auto const* log = output.output.get_pointer<WebView::ConsoleLog>(); log && bridge_part(log->arguments))
        return;
    if (output.output.has<WebView::ConsoleGroupEnd>())
        return;
    // Drop console logs before formatting when backed up so a noisy page cannot burn CPU or memory.
    if (!reading()) {
        ++m_dropped_console;
        return;
    }
    Optional<TgkProtocol::Console> message;
    output.output.visit(
        [&](WebView::ConsoleLog const& log) {
            StringBuilder text;
            for (size_t i = 0; i < log.arguments.size() && text.length() <= max_console_text; ++i) {
                if (i > 0)
                    text.append(' ');
                auto const& argument = log.arguments[i];
                if (argument.is_string()) {
                    text.append(start_of(argument.as_string().bytes_as_string_view()));
                } else {
                    auto serialized = argument.serialized();
                    text.append(start_of(serialized.bytes_as_string_view()));
                }
            }
            message = TgkProtocol::Console { level_of(log.level), limited(text.string_view(), max_console_text) };
        },
        [&](WebView::ConsoleError const& error) {
            auto text = ByteString::formatted("Uncaught {}{}: {}", error.inside_promise ? "(in promise) "sv : ""sv, start_of(error.name.bytes_as_string_view()), start_of(error.message.bytes_as_string_view()));
            message = TgkProtocol::Console { TgkProtocol::ConsoleLevel::Error, limited(text, max_console_text) };
        },
        [&](WebView::ConsoleTrace const& trace) {
            message = TgkProtocol::Console { TgkProtocol::ConsoleLevel::Debug, limited(ByteString::formatted("Trace: {}", start_of(trace.label.bytes_as_string_view())), max_console_text) };
        },
        [](WebView::ConsoleGroupEnd const&) {});
    m_channel.send(message.release_value());
}

bool Host::bridge_part(Vector<JsonValue> const& arguments)
{
    // Bridge wire format over console.debug: ("\x01tgk", kind, more, ...chunks) where `more == "1"`
    // indicates additional console messages follow for the same logical payload.
    if (arguments.size() < 3 || !arguments[0].is_string() || arguments[0].as_string() != bridge_marker)
        return false;
    if (!arguments[1].is_string() || !arguments[2].is_string()) {
        warnln("tgk-ladybird-host: ignoring malformed page bridge message");
        return true;
    }
    for (size_t i = 3; i < arguments.size(); ++i) {
        if (!arguments[i].is_string())
            continue;
        auto const& part = arguments[i].as_string();
        if (m_message.length() + part.bytes().size() > max_message_length)
            m_message_too_long = true;
        else if (!m_message_too_long)
            m_message.append(part);
    }
    if (arguments[2].as_string() == "1"sv)
        return true;
    if (m_message_too_long) {
        warnln("tgk-ladybird-host: dropped page message exceeding {} bytes", max_message_length);
    } else {
        // JS strings can contain lone surrogates; sanitize to valid UTF-8 for the wire protocol.
        auto kind = String::from_wtf8_with_replacement_character(arguments[1].as_string().bytes_as_string_view());
        TgkProtocol::PageMessage message { kind, String::from_wtf8_with_replacement_character(m_message.string_view()) };
        if (kind == "reply"sv && m_replies_owed > 0) {
            --m_replies_owed;
            (void)reading();
            m_channel.send(message);
        } else if (kind == "rendered"sv) {
            send_latest(move(message));
        } else {
            send_or_drop(message, m_dropped_events);
        }
    }
    m_message.clear();
    m_message_too_long = false;
    return true;
}

}
