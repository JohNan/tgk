/*
 * Headless Ladybird view that presents frames in CPU memory for delivery over the frame ring.
 *
 * SPDX-License-Identifier: MIT
 */

#pragma once

#include <AK/Function.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/Vector.h>
#include <LibCore/Timer.h>
#include <LibGfx/Bitmap.h>
#include <LibGfx/ShareableBitmap.h>
#include <LibWebView/HeadlessWebView.h>

namespace TgkHost {

class HostView final : public WebView::HeadlessWebView {
public:
    static ErrorOr<NonnullOwnPtr<HostView>> create(Core::AnonymousBuffer theme, Web::DevicePixelSize, double device_pixel_ratio, Web::CSS::PreferredColorScheme);

    void resize(Web::DevicePixelSize, double device_pixel_ratio);
    void set_color_scheme(Web::CSS::PreferredColorScheme);
    void set_max_fps(double max_fps);
    void set_page_zoom(double level);
    void paste(String const& text);

    Gfx::Bitmap const* front_bitmap() const;

    // Clamps `bitmap` to the viewport size (backing stores can be slightly larger, or smaller
    // while a resize is still in flight).
    Gfx::IntSize frame_size(Gfx::Bitmap const& bitmap) const;

    Function<void(Gfx::IntRect damage, Gfx::IntSize size)> on_present;
    Function<void(String text)> on_clipboard_write;

    void take_screenshot();
    Function<void(Gfx::ShareableBitmap const&)> on_screenshot;
    Function<void()> on_state_change;

    virtual void prepare_page_for_navigable(WebView::WebContentPage&) override;

private:
    HostView(Core::AnonymousBuffer theme, Web::DevicePixelSize, double device_pixel_ratio, Web::CSS::PreferredColorScheme);

    virtual void did_accept_presented_backing_store(i32 bitmap_id, Gfx::IntRect damage) override;
    virtual void insert_clipboard_item(Web::Clipboard::SystemClipboardItem) override;
    virtual void did_receive_screenshot(Badge<WebView::ViewImplementation>, Gfx::ShareableBitmap const&) override;
    virtual void did_change_state() override;
    virtual void update_zoom() override;

    Web::CSS::PreferredColorScheme m_color_scheme;
    // Persistent zoom factor applied across navigations instead of Ladybird's per-site setting.
    double m_page_zoom { 1.0 };
    // Auto-close timers for temporary child views created by `window.open` / `target=_blank`.
    Vector<NonnullRefPtr<Core::Timer>> m_blank_window_timers;
};

}
