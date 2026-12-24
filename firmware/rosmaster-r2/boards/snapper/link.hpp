#pragma once

// Snapper's authenticated link between a serial port and the Application.
//
// It answers the session handshake itself and passes every other frame on, still
// encoded: the Application authenticates it and rejects replays. Without a
// session nothing is passed on.
//
// Port needs read(byte, gap) -> bool and write(data, length) -> bool.

#include "r2/hal/interfaces.hpp"
#include "r2/protocol/session.hpp"
#include "r2/protocol/wire.hpp"

#include <algorithm>
#include <array>
#include <cstddef>
#include <cstdint>

namespace snapper {

template <class Port>
class Link final : public r2::hal::Transport {
public:
    Link(Port& port, const r2::protocol::SessionIdentity& identity) noexcept
        : port_(port), handshake_(identity) {}

    // Drain the port. App needs begin_session() and end_session(). Call once
    // before each control cycle.
    template <class App>
    void poll(App& app) noexcept {
        std::uint8_t byte = 0U;
        bool gap = false;
        // Bounded, so a flood cannot hold up the control cycle.
        for (std::size_t i = 0U; i < 512U && port_.read(byte, gap); ++i) {
            if (gap) {
                discard_ = true;
            }
            if (byte != 0U) {
                if (used_ >= rx_.size() - 1U) {
                    discard_ = true;
                }
                if (!discard_) {
                    rx_[used_++] = byte;
                }
                continue;
            }
            if (!discard_ && used_ > 0U) {
                rx_[used_++] = 0U;
                accept(app);
            }
            discard_ = false;
            used_ = 0U;
        }
    }

    [[nodiscard]] bool ready() const noexcept {
        return handshake_.state() == r2::protocol::SessionState::ready;
    }

    [[nodiscard]] std::size_t read(std::uint8_t* const destination,
                                   const std::size_t capacity) noexcept override {
        if (taken_ == queued_) {
            taken_ = queued_ = 0U;
            return 0U;
        }
        const auto& frame = queue_[taken_++];
        if (frame.length > capacity) {
            return 0U;
        }
        std::copy_n(frame.bytes.begin(), frame.length, destination);
        return frame.length;
    }

    [[nodiscard]] bool write(const std::uint8_t* const source,
                             const std::size_t length) noexcept override {
        return port_.write(source, length);
    }

private:
    // Message type of a frame, read before it is authenticated, so it only picks
    // which key to try. The header starts 52 32 01 00 type, which COBS encodes as
    // 04 52 32 01 <code> type.
    [[nodiscard]] bool looks_like_hello() const noexcept {
        return used_ > 5U && rx_[5] == static_cast<std::uint8_t>(r2::protocol::MessageType::hello);
    }

    template <class App>
    void accept(App& app) noexcept {
        if (!looks_like_hello()) {
            // The Application takes the whole queue every cycle. If it is full the
            // frame is dropped and the host sees no acknowledgement.
            if (ready() && queued_ < queue_.size()) {
                std::copy_n(rx_.begin(), used_, queue_[queued_].bytes.begin());
                queue_[queued_++].length = used_;
            }
            return;
        }
        r2::protocol::EncodedFrame reply{};
        const auto event = handshake_.accept(rx_.data(), used_, reply, [this, &app] {
            taken_ = queued_ = 0U;
            app.end_session();
        });
        if (event == r2::protocol::SessionEvent::failed) {
            app.end_session();
        }
        if (event == r2::protocol::SessionEvent::ready) {
            app.begin_session(handshake_.inbound(), handshake_.outbound());
        }
        if (reply.length != 0U) {
            (void)port_.write(reply.bytes.data(), reply.length);
        }
    }

    Port& port_;
    r2::protocol::SessionHandshake handshake_;
    std::array<std::uint8_t, r2::protocol::kMaximumEncodedFrame> rx_{};
    std::array<r2::protocol::EncodedFrame, 4U> queue_{};
    std::size_t used_{0U};
    std::size_t queued_{0U};
    std::size_t taken_{0U};
    bool discard_{false};
};

}  // namespace snapper
