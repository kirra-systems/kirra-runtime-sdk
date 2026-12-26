#pragma once

// The one command of the watchdog bench image: stop servicing the watchdog.
//
// It is accepted only under the key of the current session, with an increasing
// sequence number and an exact payload. Nothing here touches hardware.

#include "r2/hal/interfaces.hpp"
#include "r2/protocol/wire.hpp"

#include <algorithm>
#include <array>
#include <cstddef>
#include <cstdint>
#include <cstring>

namespace watchdog_bench {

using Key = std::array<std::uint8_t, r2::protocol::kMacKeySize>;

inline constexpr std::uint32_t kFeature = 4U;  // in the handshake; 1 and 2 are pulses
inline constexpr std::array<std::uint8_t, 8U> kHang{{'B', 'W', 'D', '1', 'H', 'A', 'N', 'G'}};

class HangTest {
public:
    // Whether the watchdog caused the reset that started this run.
    HangTest(r2::hal::Transport& link, const bool watchdog_reset) noexcept
        : link_(link), watchdog_reset_(watchdog_reset) {}

    void begin_session(const Key& inbound, const Key& outbound) noexcept {
        in_ = inbound;
        out_ = outbound;
        received_ = sent_ = kFirstSequence;
        open_ = true;
    }
    void end_session() noexcept {
        open_ = false;
        in_.fill(0U);
        out_.fill(0U);
    }

    // Read the link. True once the command was accepted and its answer is queued.
    [[nodiscard]] bool requested(const std::uint32_t uptime_ms) noexcept {
        std::array<std::uint8_t, r2::protocol::kMaximumEncodedFrame> wire{};
        while (const std::size_t length = link_.read(wire.data(), wire.size())) {
            r2::protocol::Frame frame{};
            if (!open_ ||
                r2::protocol::decode_authenticated(wire.data(), length, in_, frame) !=
                    r2::protocol::DecodeStatus::ok ||
                frame.sequence <= received_) {
                continue;
            }
            received_ = frame.sequence;
            if (frame.type == r2::protocol::MessageType::diagnostics &&
                frame.payload_length == kHang.size() &&
                std::equal(kHang.begin(), kHang.end(), frame.payload.begin())) {
                // Without an answer the host cannot time it, so do not hang either.
                return report(uptime_ms, frame.sequence);
            }
        }
        return false;
    }

    // "SWD1", caused by the watchdog, 0, 0, 0, uptime u32, accepted sequence u32 (or 0).
    bool report(const std::uint32_t uptime_ms, const std::uint32_t accepted = 0U) noexcept {
        if (!open_ || sent_ == UINT32_MAX) {
            return false;
        }
        r2::protocol::Frame frame{};
        frame.type = r2::protocol::MessageType::diagnostics;
        frame.sequence = ++sent_;
        frame.payload_length = 16U;
        std::memcpy(frame.payload.data(), "SWD1", 4U);
        frame.payload[4] = watchdog_reset_ ? 1U : 0U;
        for (std::size_t i = 0U; i < 4U; ++i) {
            frame.payload[8U + i] = static_cast<std::uint8_t>(uptime_ms >> (8U * i));
            frame.payload[12U + i] = static_cast<std::uint8_t>(accepted >> (8U * i));
        }
        r2::protocol::EncodedFrame wire{};
        return r2::protocol::encode_authenticated(frame, out_, wire) &&
               link_.write(wire.bytes.data(), wire.length);
    }

private:
    static constexpr std::uint32_t kFirstSequence = 2U;  // the handshake used two

    r2::hal::Transport& link_;
    bool watchdog_reset_;
    bool open_{false};
    Key in_{};
    Key out_{};
    std::uint32_t received_{0U};
    std::uint32_t sent_{0U};
};

}  // namespace watchdog_bench
