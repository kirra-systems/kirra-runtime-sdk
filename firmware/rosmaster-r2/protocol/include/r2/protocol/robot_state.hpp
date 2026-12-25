#pragma once

// ROBOT_STATE payload, layout 1 (docs/PROTOCOL.md §ROBOT_STATE). 32 bytes,
// little-endian. The frame's source_time_us is the MCU time of the reading.

#include <algorithm>
#include <array>
#include <cmath>
#include <cstddef>
#include <cstdint>

namespace r2::protocol {

inline constexpr std::size_t kRobotStatePayloadSize = 32U;
inline constexpr std::uint8_t kRobotStateLayout = 1U;
inline constexpr std::uint16_t kRobotStateActuationLocked = 1U;
inline constexpr std::int16_t kRobotStateUnknown = INT16_MIN;
inline constexpr std::uint16_t kRobotStateNone = UINT16_MAX;

struct RobotState {
    std::uint8_t safety_state{0U};
    bool actuation_locked{false};
    std::uint32_t active_faults{0U};
    std::uint32_t latched_faults{0U};
    std::uint32_t left_count{0U};  // modulo 2^32
    std::uint32_t right_count{0U};
    std::int16_t left_mm_s{kRobotStateUnknown};
    std::int16_t right_mm_s{kRobotStateUnknown};
    std::uint16_t battery_mv{kRobotStateNone};
    std::int16_t steering_mrad{kRobotStateUnknown};  // requested, not measured
    std::uint16_t command_age_ms{kRobotStateNone};
};

// Scale to thousandths. Not finite becomes unknown; out of range saturates.
[[nodiscard]] inline std::int16_t to_milli(const double value) noexcept {
    if (!std::isfinite(value)) {
        return kRobotStateUnknown;
    }
    return static_cast<std::int16_t>(std::clamp(value * 1'000.0, -32'767.0, 32'767.0));
}

[[nodiscard]] inline std::array<std::uint8_t, kRobotStatePayloadSize> encode_robot_state(
    const RobotState& state) noexcept {
    std::array<std::uint8_t, kRobotStatePayloadSize> out{};
    std::size_t at = 0U;
    const auto put = [&out, &at](const std::uint32_t value, const unsigned bytes) {
        for (unsigned i = 0U; i < bytes; ++i) {
            out[at++] = static_cast<std::uint8_t>(value >> (8U * i));
        }
    };
    put(kRobotStateLayout, 1U);
    put(state.safety_state, 1U);
    put(state.actuation_locked ? kRobotStateActuationLocked : 0U, 2U);
    put(state.active_faults, 4U);
    put(state.latched_faults, 4U);
    put(state.left_count, 4U);
    put(state.right_count, 4U);
    put(static_cast<std::uint16_t>(state.left_mm_s), 2U);
    put(static_cast<std::uint16_t>(state.right_mm_s), 2U);
    put(state.battery_mv, 2U);
    put(static_cast<std::uint16_t>(state.steering_mrad), 2U);
    put(state.command_age_ms, 2U);
    return out;  // the last two bytes are reserved and zero
}

}  // namespace r2::protocol
