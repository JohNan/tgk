/*
 * SPDX-License-Identifier: MIT
 */

#include <AK/ByteBuffer.h>
#include <AK/Format.h>
#include <AK/Hex.h>
#include <LibCore/File.h>

#include "Protocol.h"
#include "ProtocolCheck.h"

namespace TgkHost {

template<typename Direction>
static ErrorOr<StringView> round_trip(ReadonlyBytes bytes, ErrorOr<Direction> (*decode)(u16, ReadonlyBytes), ByteBuffer& encoded)
{
    if (bytes.size() < TgkProtocol::header_length)
        return Error::from_string_literal("frame shorter than header");
    auto header = TRY(TgkProtocol::parse_header(bytes.slice(0, TgkProtocol::header_length)));
    if (bytes.size() != TgkProtocol::header_length + header.length)
        return Error::from_string_literal("frame length does not match header");
    auto message = TRY(decode(header.code, bytes.slice(TgkProtocol::header_length)));
    TRY(message.visit([&](auto const& alternative) { return TgkProtocol::encode_message(encoded, alternative); }));
    return TgkProtocol::message_name(message);
}

// Verify that WTF-8 strings containing lone surrogates (which AK strings can hold) are sanitized
// to UTF-8 U+FFFD on the wire.
static ErrorOr<bool> sends_well_formed_text()
{
    ByteBuffer encoded;
    TRY(TgkProtocol::encode_message(encoded, TgkProtocol::Notice { String::from_utf8_without_validation("a\xed\xa0\x80z"sv.bytes()) }));
    auto header = TRY(TgkProtocol::parse_header(encoded.bytes().slice(0, TgkProtocol::header_length)));
    auto message = TRY(TgkProtocol::decode_from_host(header.code, encoded.bytes().slice(TgkProtocol::header_length)));
    auto const* notice = message.get_pointer<TgkProtocol::Notice>();
    return notice && notice->text == "a\xef\xbf\xbdz"sv;
}

ErrorOr<int> check_protocol(StringView path)
{
    auto file = TRY(Core::File::open(path, Core::File::OpenMode::Read));
    auto text = TRY(file->read_until_eof());
    size_t checked = 0;
    size_t failed = 0;
    for (auto line : StringView { text }.split_view('\n')) {
        if (line.is_empty() || line.starts_with('#'))
            continue;
        auto fields = line.split_view(' ');
        if (fields.size() != 3) {
            warnln("malformed line: {}", line);
            ++failed;
            continue;
        }
        auto direction = fields[0];
        auto name = fields[1];
        auto bytes = TRY(decode_hex(fields[2]));
        ByteBuffer encoded;
        auto decoded = direction == "ToHost"sv
            ? round_trip<TgkProtocol::ToHost>(bytes, TgkProtocol::decode_to_host, encoded)
            : round_trip<TgkProtocol::FromHost>(bytes, TgkProtocol::decode_from_host, encoded);
        ++checked;
        if (decoded.is_error()) {
            warnln("{} {}: {}", direction, name, decoded.error());
            ++failed;
        } else if (decoded.value() != name) {
            warnln("{} {}: decoded as {}", direction, name, decoded.value());
            ++failed;
        } else if (encoded.bytes() != bytes.bytes()) {
            warnln("{} {}: re-encoded bytes differ", direction, name);
            ++failed;
        }
    }
    if (checked == 0) {
        warnln("{} contains no vectors", path);
        return 1;
    }
    outln("{} of {} golden vectors round-tripped cleanly", checked - failed, checked);
    auto well_formed = sends_well_formed_text();
    if (well_formed.is_error() || !well_formed.value()) {
        warnln("lone surrogate was not replaced with U+FFFD on the wire");
        return 1;
    }
    return failed == 0 ? 0 : 1;
}

}
