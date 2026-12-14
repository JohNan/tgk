/*
 * SPDX-License-Identifier: MIT
 */

#include <LibCore/ArgsParser.h>

#include "HostApplication.h"

namespace TgkHost {

HostApplication::HostApplication(Optional<ByteString> helper_directory)
    : WebView::Application(move(helper_directory))
{
}

void HostApplication::create_platform_arguments(Core::ArgsParser& args_parser)
{
    args_parser.add_option(m_hide_scrollbars, "Hide viewport scrollbars (useful for static captures)", "hide-scrollbars");
}

void HostApplication::create_platform_options(WebView::BrowserOptions& browser_options, WebView::RequestServerOptions&, WebView::WebContentOptions& web_content_options)
{
    browser_options.headless_mode = WebView::HeadlessMode::Manual;
#ifdef AK_OS_LINUX
    // On some Linux GPU drivers, such as NVIDIA's, GPU painting discards what canvases draw right after startup.
    web_content_options.force_cpu_painting = WebView::ForceCPUPainting::Yes;
#endif
    if (m_hide_scrollbars)
        web_content_options.paint_viewport_scrollbars = WebView::PaintViewportScrollbars::No;
}

}
