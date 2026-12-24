#pragma once

// MCU side of the authenticated R2CP session (docs/PROTOCOL.md §Session).
//
//   SBC -> HELLO         device key   16-byte SBC nonce
//   MCU -> CAPABILITIES  device key   both nonces, boot, attempt, version, image digest
//   SBC -> HELLO "HFIN"  session key  transcript hash
//   MCU -> CAPS  "MFIN"  session key  transcript hash
//
// The MCU has no random source. Its nonce is an HMAC over a boot number that is
// never reused, the attempt within that boot and the SBC nonce, so every session
// has fresh keys and a recorded session cannot be replayed. No hardware access.

#include "r2/protocol/mac.hpp"
#include "r2/protocol/wire.hpp"

#include <algorithm>
#include <array>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <string_view>

namespace r2::protocol {

using SessionKey = std::array<std::uint8_t, kMacKeySize>;

struct SessionIdentity {
    SessionKey device_key{};
    std::array<std::uint8_t, 32U> image_digest{};
    std::uint32_t boot{0U};  // 0 disables the session
    std::uint32_t version{0U};  // major << 16 | minor << 8 | patch
    std::uint32_t features{0U};
};

enum class SessionState : std::uint8_t { waiting, confirming, ready, disabled };
enum class SessionEvent : std::uint8_t { none, started, ready, failed };

// Sequence numbers each direction has used once a session is ready.
inline constexpr std::uint32_t kSessionFirstSequence = 2U;

class SessionHandshake {
public:
    explicit SessionHandshake(const SessionIdentity& identity) noexcept
        : identity_(identity),
          state_(identity.boot == 0U ? SessionState::disabled : SessionState::waiting) {}

    // Offer one complete wire frame. A frame that is not part of the handshake
    // returns none. started and ready fill reply. on_hello runs as soon as a new
    // HELLO is authentic, before any slow work, so the caller can stop first.
    template <class OnHello>
    [[nodiscard]] SessionEvent accept(const std::uint8_t* const wire, const std::size_t length,
                                      EncodedFrame& reply, OnHello&& on_hello) noexcept {
        if (state_ == SessionState::disabled) {
            return SessionEvent::none;
        }
        Frame in{};
        if (decode_authenticated(wire, length, identity_.device_key, in) == DecodeStatus::ok) {
            if (!valid_hello(in)) {
                return SessionEvent::none;
            }
            on_hello();
            return hello(in, wire, length, reply);
        }
        if (state_ == SessionState::confirming &&
            decode_authenticated(wire, length, inbound_, in) == DecodeStatus::ok) {
            return confirm(in, reply);
        }
        return SessionEvent::none;
    }

    void disable() noexcept { state_ = SessionState::disabled; }

    [[nodiscard]] SessionState state() const noexcept { return state_; }
    [[nodiscard]] const SessionKey& inbound() const noexcept { return inbound_; }
    [[nodiscard]] const SessionKey& outbound() const noexcept { return outbound_; }

    // HKDF-SHA256 expansion for one 32-byte block (RFC 5869).
    [[nodiscard]] static SessionKey expand(const SessionKey& prk, const char* const label,
                                           const std::size_t length) noexcept {
        std::array<std::uint8_t, 32U> info{};
        std::memcpy(info.data(), label, length);
        info[length] = 1U;
        return internal::bench_hmac_full(prk, info.data(), length + 1U);
    }

private:
    static void put32(std::uint8_t* const out, const std::uint32_t value) noexcept {
        for (unsigned i = 0U; i < 4U; ++i) {
            out[i] = static_cast<std::uint8_t>(value >> (8U * i));
        }
    }

    [[nodiscard]] static bool valid_hello(const Frame& in) noexcept {
        return in.type == MessageType::hello && in.flags == 0U && in.sequence == 1U &&
               in.payload_length == 28U && in.payload[24] == 1U && in.payload[25] == 1U &&
               in.payload[26] == kMaximumPayload && in.payload[27] == 0U;
    }

    [[nodiscard]] SessionEvent fail() noexcept {
        state_ = SessionState::disabled;
        return SessionEvent::failed;
    }

    [[nodiscard]] SessionEvent hello(const Frame& in, const std::uint8_t* const wire,
                                     const std::size_t length, EncodedFrame& reply) noexcept {
        if (attempt_ == UINT32_MAX) {
            return fail();
        }
        ++attempt_;
        state_ = SessionState::confirming;

        std::array<std::uint8_t, 43U> material{};
        constexpr std::string_view kNonceLabel{"R2CP-SNPR-MCU-NONCE"};
        std::copy(kNonceLabel.begin(), kNonceLabel.end(), material.begin());
        put32(material.data() + 19U, identity_.boot);
        put32(material.data() + 23U, attempt_);
        std::copy_n(in.payload.begin(), 16U, material.begin() + 27);
        const auto nonce = internal::hmac_sha256_truncated(identity_.device_key, material.data(),
                                                           material.size());
        SessionKey salt{};
        std::copy_n(in.payload.begin(), 16U, salt.begin());
        std::copy(nonce.begin(), nonce.end(), salt.begin() + 16);
        const auto prk = internal::bench_hmac_full(salt, identity_.device_key.data(),
                                                   identity_.device_key.size());
        inbound_ = expand(prk, "R2CP-SBC-TO-MCU-V1", 18U);
        outbound_ = expand(prk, "R2CP-MCU-TO-SBC-V1", 18U);

        Frame caps{};
        caps.type = MessageType::capabilities;
        caps.flags = 2U;
        caps.sequence = 1U;
        caps.payload_length = 84U;
        auto* const out = caps.payload.data();
        constexpr std::array<std::uint8_t, 4U> kBoardId{{'S', 'N', 'P', 'R'}};
        std::copy(kBoardId.begin(), kBoardId.end(), out);
        std::copy(salt.begin(), salt.end(), out + 4);
        put32(out + 36U, identity_.boot);
        put32(out + 40U, attempt_);
        put32(out + 44U, identity_.features);
        put32(out + 48U, identity_.version);
        std::copy(identity_.image_digest.begin(), identity_.image_digest.end(), out + 52);
        if (!encode_authenticated(caps, identity_.device_key, reply)) {
            return fail();
        }
        internal::Sha256Ctx context{};
        internal::sha256_init(context);
        internal::sha256_update(context, wire, length);
        internal::sha256_update(context, reply.bytes.data(), reply.length);
        transcript_ = internal::sha256_finalize(context);
        return SessionEvent::started;
    }

    [[nodiscard]] SessionEvent confirm(const Frame& in, EncodedFrame& reply) noexcept {
        if (in.type != MessageType::hello || in.sequence != 2U || in.flags != 0U ||
            in.payload_length != 36U || std::memcmp(in.payload.data(), "HFIN", 4U) != 0 ||
            std::memcmp(in.payload.data() + 4, transcript_.data(), 32U) != 0) {
            return SessionEvent::none;
        }
        Frame out{};
        out.type = MessageType::capabilities;
        out.flags = 2U;
        out.sequence = kSessionFirstSequence;
        out.payload_length = 36U;
        std::memcpy(out.payload.data(), "MFIN", 4U);
        std::copy(transcript_.begin(), transcript_.end(), out.payload.begin() + 4);
        if (!encode_authenticated(out, outbound_, reply)) {
            return fail();
        }
        state_ = SessionState::ready;
        return SessionEvent::ready;
    }

    SessionIdentity identity_;
    SessionState state_;
    SessionKey inbound_{}, outbound_{}, transcript_{};
    std::uint32_t attempt_{0U};
};

}  // namespace r2::protocol
