#pragma once

// IMU payload, layout 1 (docs/PROTOCOL.md §IMU). 32 bytes, little-endian. The
// frame's source_time_us is the MCU time of the reading.

#include <array>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstring>

namespace r2::protocol {

inline constexpr std::size_t kImuPayloadSize = 32U;
inline constexpr std::uint8_t kImuLayout = 1U;
inline constexpr std::uint8_t kImuValid = 1U;

struct ImuReport {
    std::array<float, 3U> acceleration_mps2{};  // sensor axes, gravity included
    std::array<float, 3U> rotation_rad_s{};
    float temperature_c{0.0F};
    bool valid{false};
};

// A reading that is not valid or not finite is sent as absent, all zero.
[[nodiscard]] inline std::array<std::uint8_t, kImuPayloadSize> encode_imu_report(
    const ImuReport& report) noexcept {
    std::array<std::uint8_t, kImuPayloadSize> out{};
    out[0] = kImuLayout;
    const std::array<float, 7U> values{
        report.acceleration_mps2[0], report.acceleration_mps2[1], report.acceleration_mps2[2],
        report.rotation_rad_s[0],    report.rotation_rad_s[1],    report.rotation_rad_s[2],
        report.temperature_c};
    bool good = report.valid;
    for (const float value : values) {
        good = good && std::isfinite(value);
    }
    if (!good) {
        return out;
    }
    out[1] = kImuValid;
    std::size_t at = 4U;
    for (const float value : values) {
        std::uint32_t bits = 0U;
        std::memcpy(&bits, &value, sizeof(bits));
        for (unsigned i = 0U; i < 4U; ++i) {
            out[at++] = static_cast<std::uint8_t>(bits >> (8U * i));
        }
    }
    return out;
}

}  // namespace r2::protocol
