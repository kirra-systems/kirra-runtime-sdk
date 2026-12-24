#pragma once

// Authenticated serial peer for the drive bench image (Snapper).
//
// The three-message handshake is the encoder image's, with its own identity and
// nonce label. After it, the board accepts one more message: a timed pulse (pulse_control.hpp)
// under the session key, with a strictly increasing sequence number. Any new
// handshake stops the actuators first. Nothing here touches hardware, so the
// host tests run this exact code.

#include "pulse_control.hpp"

#include "r2/hal/interfaces.hpp"
#include "r2/protocol/mac.hpp"
#include "r2/protocol/wire.hpp"

#include <algorithm>
#include <array>
#include <cstddef>
#include <cstdint>
#include <cstring>

namespace drive_bench {

namespace protocol = r2::protocol;
namespace crypto = r2::protocol::internal;
using Key = std::array<std::uint8_t, 32U>;

struct Identity {
    Key device_key{};
    Key image_digest{};
    std::uint32_t boot{0U};
    std::uint32_t version{0U};  // major << 16 | minor << 8 | patch
};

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

[[nodiscard]] inline Key expand(const Key& prk, const char* label,
                                const std::size_t length) noexcept {
    std::array<std::uint8_t, 32U> info{};
    std::memcpy(info.data(), label, length);
    info[length] = 1U;
    return crypto::bench_hmac_full(prk, info.data(), length + 1U);
}

// Actions needs start(Pulse) -> Result and stop(), both safe against interrupts.
template <class Actions>
class Peer {
public:
    enum class State : std::uint8_t { waiting, confirming, ready, disabled };

    Peer(const Identity& identity, Actions& actions) noexcept
        : identity_(identity),
          actions_(actions),
          state_(identity.boot == 0U ? State::disabled : State::waiting) {}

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
        if (state_ != State::ready || transmitting()) {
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

    [[nodiscard]] State state() const noexcept { return state_; }

private:
    void send(protocol::Frame& frame) noexcept {
        if (tx_sequence_ == UINT32_MAX) {
            fail();
            return;
        }
        frame.sequence = ++tx_sequence_;
        if (!protocol::encode_authenticated(frame, outbound_, tx_)) {
            fail();
        }
    }

    void fail() noexcept {
        actions_.stop();
        state_ = State::disabled;
        tx_.length = 0U;
        sent_ = 0U;
    }

    void accept() noexcept {
        if (state_ == State::disabled) {
            return;
        }
        protocol::Frame in{};
        if (protocol::decode_authenticated(rx_.data(), used_, identity_.device_key, in) ==
            protocol::DecodeStatus::ok) {
            hello(in);
            return;
        }
        if (state_ == State::waiting ||
            protocol::decode_authenticated(rx_.data(), used_, inbound_, in) !=
                protocol::DecodeStatus::ok) {
            return;
        }
        if (state_ == State::confirming) {
            confirm(in);
        } else {
            command(in);
        }
    }

    void hello(const protocol::Frame& in) noexcept {
        if (in.type != protocol::MessageType::hello || in.flags != 0U || in.sequence != 1U ||
            in.payload_length != 28U || in.payload[24] != 1U || in.payload[25] != 1U ||
            in.payload[26] != 192U || in.payload[27] != 0U) {
            return;
        }
        actions_.stop();
        if (attempt_ == UINT32_MAX) {
            fail();
            return;
        }
        ++attempt_;
        state_ = State::confirming;

        std::array<std::uint8_t, 43U> material{};
        std::memcpy(material.data(), "R2CP-SNPR-MCU-NONCE", 19U);
        put32(material.data() + 19U, identity_.boot);
        put32(material.data() + 23U, attempt_);
        std::copy_n(in.payload.begin(), 16U, material.begin() + 27);
        const auto nonce = crypto::hmac_sha256_truncated(identity_.device_key, material.data(),
                                                         material.size());
        Key salt{};
        std::copy_n(in.payload.begin(), 16U, salt.begin());
        std::copy(nonce.begin(), nonce.end(), salt.begin() + 16);
        const auto prk = crypto::bench_hmac_full(salt, identity_.device_key.data(),
                                                 identity_.device_key.size());
        inbound_ = expand(prk, "R2CP-SBC-TO-MCU-V1", 18U);
        outbound_ = expand(prk, "R2CP-MCU-TO-SBC-V1", 18U);

        protocol::Frame caps{};
        caps.type = protocol::MessageType::capabilities;
        caps.flags = 2U;
        caps.sequence = 1U;
        caps.payload_length = 84U;
        auto* const out = caps.payload.data();
        std::memcpy(out, "SNPR", 4U);
        std::copy(salt.begin(), salt.end(), out + 4);
        put32(out + 36U, identity_.boot);
        put32(out + 40U, attempt_);
        put32(out + 44U, 3U);  // features: timed motor pulse, timed servo pulse
        put32(out + 48U, identity_.version);
        std::copy(identity_.image_digest.begin(), identity_.image_digest.end(), out + 52);
        // A reply may replace a report that is still being sent. The host reads
        // the broken frame as noise and retries.
        sent_ = 0U;
        if (!protocol::encode_authenticated(caps, identity_.device_key, tx_)) {
            fail();
            return;
        }
        crypto::Sha256Ctx context{};
        crypto::sha256_init(context);
        crypto::sha256_update(context, rx_.data(), used_);
        crypto::sha256_update(context, tx_.bytes.data(), tx_.length);
        transcript_ = crypto::sha256_finalize(context);
    }

    void confirm(const protocol::Frame& in) noexcept {
        if (in.type != protocol::MessageType::hello || in.sequence != 2U || in.flags != 0U ||
            in.payload_length != 36U || std::memcmp(in.payload.data(), "HFIN", 4U) != 0 ||
            std::memcmp(in.payload.data() + 4, transcript_.data(), 32U) != 0) {
            return;
        }
        rx_sequence_ = 2U;
        tx_sequence_ = 1U;
        state_ = State::ready;
        protocol::Frame out{};
        out.type = protocol::MessageType::capabilities;
        out.flags = 2U;
        out.payload_length = 36U;
        std::memcpy(out.payload.data(), "MFIN", 4U);
        std::copy(transcript_.begin(), transcript_.end(), out.payload.begin() + 4);
        send(out);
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

    Identity identity_;
    Actions& actions_;
    State state_;
    Key inbound_{}, outbound_{}, transcript_{};
    std::uint32_t attempt_{0U};
    std::uint32_t rx_sequence_{0U};
    std::uint32_t tx_sequence_{0U};
    std::array<std::uint8_t, protocol::kMaximumEncodedFrame> rx_{};
    std::size_t used_{0U};
    std::size_t sent_{0U};
    bool discard_{false};
    protocol::EncodedFrame tx_{};
};

}  // namespace drive_bench
