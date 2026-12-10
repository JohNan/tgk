/*
 * Golden-vector round-trip verifier for the C++ side of the wire protocol.
 *
 * SPDX-License-Identifier: MIT
 */

#pragma once

#include <AK/Error.h>
#include <AK/StringView.h>

namespace TgkHost {

// Verifies every golden vector in `path` decodes and re-encodes identically; returns exit code 0 on pass.
ErrorOr<int> check_protocol(StringView path);

}
