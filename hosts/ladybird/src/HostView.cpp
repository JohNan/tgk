/*
 * SPDX-License-Identifier: MIT
 */

#include <LibCore/EventLoop.h>
#include <LibGfx/SharedImageBuffer.h>
#include <LibWebView/PageBackingStores.h>
#include <LibWebView/WebContentPage.h>

#include "HostView.h"

namespace TgkHost {

ErrorOr<NonnullOwnPtr<HostView>> HostView::create(Core::AnonymousBuffer theme, Web::DevicePixelSize size, double device_pixel_ratio, Web::CSS::PreferredColorScheme color_scheme)
{
    auto view = adopt_own(*new HostView(move(theme), size, device_pixel_ratio, color_scheme));
    // Start hidden until the first requested navigation commits so the initial blank page doesn't flash.
    TRY(view->initialize_tab(Web::HTML::VisibilityState::Hidden));
    view->set_presents_from_cpu_memory(true);
    view->set_preferred_color_scheme(color_scheme);
    // Page bridge messages and JS errors travel over console output, so always enable forwarding.
    view->start_sending_console_output(true, true);
    return view;
}

static constexpr auto blank_window_lifetime = AK::Duration::from_seconds(5);

HostView::HostView(Core::AnonymousBuffer theme, Web::DevicePixelSize size, double device_pixel_ratio, Web::CSS::PreferredColorScheme color_scheme)
    : HeadlessWebView(move(theme), size)
    , m_color_scheme(color_scheme)
{
    m_device_pixel_ratio = device_pixel_ratio;

    // Redirect `window.open` / `target=_blank` navigations into this view since tgk is single-window.
    // Close temporary child views after `blank_window_lifetime` if they never navigate away from about:.
    on_new_web_view = [this](auto, auto, WebView::CanonicalTraversable& traversable) {
        auto& window = adopt_child_web_view(HeadlessWebView::create_child(*this, traversable));
        m_blank_window_timers.remove_all_matching([](auto const& timer) { return !timer->is_active(); });
        auto timer = Core::Timer::create_single_shot(blank_window_lifetime, [window = window.make_weak_ptr<HeadlessWebView>()] {
            if (window && window->url().scheme() == "about"sv)
                window->request_close();
        });
        timer->start();
        m_blank_window_timers.append(move(timer));
        window.on_url_change = [this, &window, moved = false](URL::URL const& url) mutable {
            if (moved || url.scheme() == "about"sv)
                return;
            moved = true;
            // Defer closing so we don't destroy `window` while still inside its callback.
            Core::deferred_invoke([this, url, window = window.make_weak_ptr<HeadlessWebView>()] {
                load_from_browser_ui(url);
                if (window)
                    window->request_close();
            });
        };
        return window.handle();
    };
}

void HostView::resize(Web::DevicePixelSize size, double device_pixel_ratio)
{
    m_device_pixel_ratio = device_pixel_ratio;
    reset_viewport_size(size);
}

void HostView::set_color_scheme(Web::CSS::PreferredColorScheme color_scheme)
{
    m_color_scheme = color_scheme;
    set_preferred_color_scheme(color_scheme);
}

void HostView::set_max_fps(double max_fps)
{
    if (max_fps > 0)
        set_display_metadata({}, max_fps, {});
}

void HostView::set_page_zoom(double level)
{
    m_page_zoom = WebView::clamp_zoom_level(level);
    set_zoom(m_page_zoom);
}

void HostView::update_zoom()
{
    // Override Ladybird's per-origin zoom reset so tgk's requested zoom sticks across navigations.
    m_zoom_level = m_page_zoom;
    HeadlessWebView::update_zoom();
}

void HostView::prepare_page_for_navigable(WebView::WebContentPage& page)
{
    // Re-apply tgk's color scheme directly on the new WebContentPage, since Ladybird initializes
    // new pages with the default browser preference before attaching them to the tab.
    HeadlessWebView::prepare_page_for_navigable(page);
    set_preferred_color_scheme(m_color_scheme);
    page.async_set_preferred_color_scheme(m_color_scheme);
}

Gfx::Bitmap const* HostView::front_bitmap() const
{
    auto frame = backing_stores().displayed_frame();
    if (!frame.has_value() || !frame->shared_image_buffer)
        return nullptr;
    return frame->shared_image_buffer->bitmap_if_present();
}

Gfx::IntSize HostView::frame_size(Gfx::Bitmap const& bitmap) const
{
    auto viewport = viewport_size();
    return {
        min(viewport.width().value(), bitmap.width()),
        min(viewport.height().value(), bitmap.height()),
    };
}

void HostView::paste(String const& text)
{
    // Seed Ladybird's internal clipboard directly (without echoing back to tgk's terminal clipboard).
    Web::Clipboard::SystemClipboardItem item;
    item.system_clipboard_representations.append({ "text/plain"_string, text.to_byte_string() });
    HeadlessWebView::insert_clipboard_item(move(item));
    paste_from_clipboard(Web::Clipboard::PasteMode::PlainTextOnly);
}

void HostView::insert_clipboard_item(Web::Clipboard::SystemClipboardItem item)
{
    for (auto const& representation : item.system_clipboard_representations) {
        auto const* text = representation.data.get_pointer<ByteString>();
        if (text && representation.name == "text/plain"sv && on_clipboard_write) {
            on_clipboard_write(String::from_wtf8_with_replacement_character(*text));
            break;
        }
    }
    HeadlessWebView::insert_clipboard_item(move(item));
}

void HostView::take_screenshot()
{
    // `true` captures starting from the current scroll offset so the top-left matches the viewport.
    page().async_take_document_screenshot(request_screenshot_of_page(), true);
}

void HostView::did_receive_screenshot(Badge<WebView::ViewImplementation>, Gfx::ShareableBitmap const& screenshot)
{
    // Intercept before HeadlessWebView's default handler, which would save a PNG to disk.
    if (on_screenshot)
        on_screenshot(screenshot);
}

void HostView::did_change_state()
{
    if (on_state_change)
        on_state_change();
}

void HostView::did_accept_presented_backing_store(i32, Gfx::IntRect damage)
{
    auto const* bitmap = front_bitmap();
    if (bitmap && on_present)
        on_present(damage, frame_size(*bitmap));
}

}
