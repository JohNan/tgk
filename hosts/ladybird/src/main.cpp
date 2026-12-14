/*
 * tgk-ladybird-host: headless Ladybird host for web rendering and sandboxed image decoding.
 *
 * Launched by tgk with a connected Unix socket on stdin (carrying the wire protocol from
 * Protocol.h) and stdout/stderr redirected to a log file or /dev/null. Exits cleanly when the
 * socket closes. Run with `--check-protocol FILE` to verify the golden protocol vectors.
 *
 * SPDX-License-Identifier: MIT
 */

#include <AK/LexicalPath.h>
#include <LibCore/EventLoop.h>
#include <LibCore/System.h>
#include <LibGfx/SystemTheme.h>
#include <LibMain/Main.h>
#include <LibWebCommon/WebView/Utilities.h>
#include <fcntl.h>
#include <signal.h>
#include <sys/socket.h>
#include <unistd.h>

#include "Channel.h"
#include "Host.h"
#include "HostApplication.h"
#include "ProtocolCheck.h"

#ifndef TGK_HOST_VERSION
#    error "TGK_HOST_VERSION must be defined to the tgk version string"
#endif
#ifndef TGK_LADYBIRD_REVISION
#    error "TGK_LADYBIRD_REVISION must be defined to the Ladybird Git revision"
#endif

// Prefer the build-time helper path for dev builds; fall back to the host's own directory in
// packaged runtimes.
static ErrorOr<ByteString> helper_directory()
{
#ifdef TGK_LADYBIRD_HELPERS
    return ByteString { TGK_LADYBIRD_HELPERS };
#else
    return ByteString { LexicalPath { TRY(Core::System::current_executable_path()) }.dirname() };
#endif
}

// Dup the control socket to a CLOEXEC descriptor and point stdin at /dev/null so spawned Ladybird
// helper processes never inherit the socket (ensuring tgk sees EOF immediately when the host exits).
static ErrorOr<int> take_control_socket()
{
    int control = fcntl(STDIN_FILENO, F_DUPFD_CLOEXEC, 3);
    if (control < 0)
        return Error::from_errno(errno);
    int null = open("/dev/null", O_RDONLY | O_CLOEXEC);
    if (null < 0 || dup2(null, STDIN_FILENO) < 0)
        return Error::from_errno(errno);
    close(null);
#ifdef AK_OS_MACOS
    // Raise SO_SNDBUF from macOS's tiny 8 KiB Unix-socket default so multi-megabyte decoded
    // images transfer smoothly; ignore failure if the OS caps it lower. On Linux the default is
    // enough, and the kernel doubles the requested size, so 4 MiB can become an 8 MiB buffer
    // that keeps the host from noticing when tgk falls behind.
    int buffer = 4 * MiB;
    (void)setsockopt(control, SOL_SOCKET, SO_SNDBUF, &buffer, sizeof(buffer));
#endif
    return control;
}

ErrorOr<int> ladybird_main(Main::Arguments arguments)
{
    if (arguments.strings.size() == 3 && arguments.strings[1] == "--check-protocol"sv)
        return TgkHost::check_protocol(arguments.strings[2]);
    if (isatty(STDIN_FILENO)) {
        warnln("tgk-ladybird-host is launched by tgk and expects the control socket on stdin");
        return 2;
    }

    // Handle peer disconnects via EPIPE rather than terminating on SIGPIPE.
    signal(SIGPIPE, SIG_IGN);
    auto control = TRY(take_control_socket());

    // Send Hello before initializing Ladybird so tgk can verify protocol compatibility immediately.
    TgkProtocol::Hello hello;
    hello.version = { TgkProtocol::version_major, TgkProtocol::version_minor };
    hello.host_version = TGK_HOST_VERSION ""_string;
    hello.ladybird_revision = TGK_LADYBIRD_REVISION ""_string;
    ByteBuffer greeting;
    TRY(TgkProtocol::encode_message(greeting, hello));
    for (auto bytes = greeting.bytes(); !bytes.is_empty();) {
        auto written = write(control, bytes.data(), bytes.size());
        if (written < 0 && errno == EINTR)
            continue;
        if (written <= 0)
            return Error::from_errno(written < 0 ? errno : EPIPE);
        bytes = bytes.slice(static_cast<size_t>(written));
    }

    auto app = TRY(TgkHost::HostApplication::create(arguments, TRY(helper_directory())));
    auto theme_path = LexicalPath::join(WebView::s_ladybird_resource_root, "themes"sv, "Default.ini"sv);
    auto theme = TRY(Gfx::load_system_theme(theme_path.string()));

    // Destroy `channel` and `host` before `app` tears down Ladybird's subsystems.
    auto channel = TRY(TgkHost::Channel::create(control));
    TgkHost::Host host { *channel, move(theme) };
    channel->on_message = [&](TgkProtocol::ToHost message) { host.handle(move(message)); };
    channel->on_close = [](StringView reason) {
        warnln("tgk-ladybird-host: {}; exiting", reason);
        Core::EventLoop::current().quit(0);
    };
    channel->start();
    return Core::EventLoop::current().exec();
}
