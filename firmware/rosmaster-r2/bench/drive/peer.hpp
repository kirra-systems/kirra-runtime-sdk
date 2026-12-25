#pragma once

// Authenticated serial peer for the drive bench image (Snapper).
//
// The handshake is r2/protocol/session.hpp, shared with the driving firmware.
// After it, the board accepts one more message: a timed pulse (pulse_control.hpp)
// under the session key, with a strictly increasing sequence number. Any new
// handshake stops the actuators first. Nothing here touches hardware, so the
// host tests run this exact code.

#include "pulse_control.hpp"

#include "r2/hal/interfaces.hpp"
#include "r2/protocol/session.hpp"
#include "r2/protocol/wire.hpp"

#include <algorithm>
#include <array>
#include <cstddef>
#include <cstdint>
#include <cstring>

namespace drive_bench {

namespace protocol = r2::protocol;
using Key = protocol::SessionKey;

using Identity = protocol::SessionIdentity;

// One periodic report. Sent as SNT1, 36 bytes, little-endian.
struct Telemetry {
    std::int64_t left{0};
    std::int64_t right{0};
    Target active{Target::none};
    std::uint16_t remaining_ms{0U};
    bool stop_key{false};
    std::uint8_t imu_state{0U};  // r2::drivers::ImuState
    std::uint8_t imu_who_am_i{0U};
    r2::hal::BatterySample battery{};
    r2::hal::ImuSample imu{};
};

inline void put16(std::uint8_t* out, const std::uint16_t value) noexcept {
    out[0] = static_cast<std::uint8_t>(value);
    out[1] = static_cast<std::uint8_t>(value >> 8U);
}

// Scaled and saturated to a signed 16-bit field.
inline void put_scaled(std::uint8_t* out, const float value, const float scale) noexcept {
    const float bounded = std::clamp(value * scale, -32'768.0F, 32'767.0F);
    put16(out, static_cast<std::uint16_t>(static_cast<std::int16_t>(bounded)));
}

inline void put32(std::uint8_t* out, const std::uint32_t value) noexcept {
    for (unsigned i = 0U; i < 4U; ++i) {
        out[i] = static_cast<std::uint8_t>(value >> (8U * i));
    }
}

// Actions needs start(Pulse) -> Result and stop(), both safe against interrupts.
template <class Actions>
class Peer {
public:
    using State = protocol::SessionState;

    // features: timed motor pulse, timed servo pulse.
    Peer(Identity identity, Actions& actions) noexcept
        : handshake_((identity.features = 3U, identity)), actions_(actions) {}

    // One received byte. gap means bytes were lost just before it.
    void receive(const std::uint8_t byte, const bool gap) noexcept {
        if (gap) {
            discard_ = true;
            used_ = 0U;
        }
        if (byte != 0U) {
            if (used_ >= rx_.size() - 1U) {
                discard_ = true;
            }
            if (!discard_) {
                rx_[used_++] = byte;
            }
            return;
        }
        if (!discard_ && used_ > 0U) {
            rx_[used_++] = 0U;
            accept();
        }
        discard_ = false;
        used_ = 0U;
    }

    [[nodiscard]] bool transmitting() const noexcept { return sent_ < tx_.length; }
    [[nodiscard]] std::uint8_t next_byte() const noexcept { return tx_.bytes[sent_]; }
    void byte_sent() noexcept {
        if (++sent_ == tx_.length) {
            sent_ = 0U;
            tx_.length = 0U;
        }
    }

    // Queue a report. Only when ready and idle.
    void report(const Telemetry& now) noexcept {
        if (state() != State::ready || transmitting()) {
            return;
        }
        protocol::Frame frame{};
        frame.type = protocol::MessageType::diagnostics;
        frame.payload_length = 36U;
        auto* const out = frame.payload.data();
        std::memcpy(out, "SNT1", 4U);
        put32(out + 4U, static_cast<std::uint32_t>(now.left));
        put32(out + 8U, static_cast<std::uint32_t>(now.right));
        out[12] = static_cast<std::uint8_t>(now.active);
        out[13] = now.imu_state;
        put16(out + 14U, now.remaining_ms);
        // Millivolts, or 0xFFFF when there is no valid reading.
        put16(out + 16U, now.battery.voltage_valid
                             ? static_cast<std::uint16_t>(now.battery.voltage_v * 1'000.0F)
                             : std::uint16_t{0xFFFFU});
        out[18] = now.imu_who_am_i;
        out[19] = now.imu.valid ? 1U : 0U;
        if (now.imu.valid) {
            for (std::size_t axis = 0U; axis < 3U; ++axis) {
                put_scaled(out + 20U + 2U * axis, now.imu.acceleration_mps2[axis], 100.0F);
                put_scaled(out + 26U + 2U * axis, now.imu.angular_velocity_rad_s[axis], 1'000.0F);
            }
            put_scaled(out + 32U, now.imu.temperature_c, 100.0F);
        }
        out[34] = now.stop_key ? 1U : 0U;
        send(frame);
    }

    [[nodiscard]] State state() const noexcept { return handshake_.state(); }

private:
    void send(protocol::Frame& frame) noexcept {
        if (tx_sequence_ == UINT32_MAX) {
            fail();
            return;
        }
        frame.sequence = ++tx_sequence_;
        if (!protocol::encode_authenticated(frame, handshake_.outbound(), tx_)) {
            fail();
        }
    }

    void fail() noexcept {
        actions_.stop();
        handshake_.disable();
        tx_.length = 0U;
        sent_ = 0U;
    }

    void accept() noexcept {
        // A reply may replace a report that is still being sent. The host reads
        // the broken frame as noise and retries.
        switch (handshake_.accept(rx_.data(), used_, tx_, [this] { actions_.stop(); })) {
            case protocol::SessionEvent::ready:
                rx_sequence_ = tx_sequence_ = protocol::kSessionFirstSequence;
                sent_ = 0U;
                return;
            case protocol::SessionEvent::started:
                sent_ = 0U;
                return;
            case protocol::SessionEvent::failed:
                fail();
                return;
            case protocol::SessionEvent::none:
                break;
        }
        protocol::Frame in{};
        if (state() == State::ready &&
            protocol::decode_authenticated(rx_.data(), used_, handshake_.inbound(), in) ==
                protocol::DecodeStatus::ok) {
            command(in);
        }
    }

    void command(const protocol::Frame& in) noexcept {
        if (in.type != protocol::MessageType::motion_command || in.flags != 0U ||
            in.sequence <= rx_sequence_) {
            return;  // wrong kind, or a replay
        }
        rx_sequence_ = in.sequence;
        Pulse pulse{};
        Result result = Result::malformed;
        if (parse(in.payload.data(), in.payload_length, pulse)) {
            result = actions_.start(pulse);
        } else {
            actions_.stop();
        }
        protocol::Frame out{};
        out.type = protocol::MessageType::command_acknowledgement;
        out.flags = 2U;
        out.payload_length = 12U;
        std::memcpy(out.payload.data(), "BAK1", 4U);
        put32(out.payload.data() + 4U, in.sequence);
        out.payload[8] = static_cast<std::uint8_t>(result);
        send(out);
    }

    protocol::SessionHandshake handshake_;
    Actions& actions_;
    std::uint32_t rx_sequence_{0U};
    std::uint32_t tx_sequence_{0U};
    std::array<std::uint8_t, protocol::kMaximumEncodedFrame> rx_{};
    std::size_t used_{0U};
    std::size_t sent_{0U};
    bool discard_{false};
    protocol::EncodedFrame tx_{};
};

}  // namespace drive_bench
