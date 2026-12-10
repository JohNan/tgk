/*
 * Headless Ladybird Application subclass for tgk-ladybird-host. Runs standalone (never attaching
 * to an existing browser session) and lets helper processes inherit the host's stdout/stderr.
 *
 * SPDX-License-Identifier: MIT
 */

#pragma once

#include <LibWebView/Application.h>

namespace TgkHost {

class HostApplication final : public WebView::Application {
    WEB_VIEW_APPLICATION(HostApplication)

public:
    explicit HostApplication(Optional<ByteString> helper_directory);

private:
    virtual void create_platform_arguments(Core::ArgsParser&) override;
    virtual void create_platform_options(WebView::BrowserOptions&, WebView::RequestServerOptions&, WebView::WebContentOptions&) override;

    virtual bool should_coordinate_browser_process() const override { return false; }
    // Let helper processes write directly to our stdout/stderr (the host log or /dev/null).
    // Capturing them creates pipes nobody drains, which deadlocks WebContent when a page logs heavily.
    virtual bool should_capture_web_content_output() const override { return false; }
    virtual bool should_use_os_geolocation() const override { return false; }

    bool m_hide_scrollbars { false };
};

}
