#pragma once

#include "r2/application/control_loop.hpp"
#include <array>
#include <cstring>

namespace app_test {

class TestClock final : public r2::hal::MonotonicClock {
public:
    std::uint64_t now_us() const noexcept override { return now_; }
    void advance(const std::uint64_t delta_us) noexcept { now_ += delta_us; }
    std::uint64_t now_{1'000'000U};
};

class TestMotors final : public r2::hal::MotorBridge {
public:
    void set_duty_q15(const std::int16_t left, const std::int16_t right) noexcept override {
        left_ = left;
        right_ = right;
        enabled_ = true;
    }
    void disable() noexcept override {
        enabled_ = false;
        left_ = 0;
        right_ = 0;
        ++disable_calls_;
    }
    bool output_enabled() const noexcept override { return enabled_; }
    std::int16_t left_{0};
    std::int16_t right_{0};
    bool enabled_{false};
    std::uint32_t disable_calls_{0U};
};

class TestSteering final : public r2::hal::SteeringActuator {
public:
    void set_pulse_us(const std::uint16_t pulse_us) noexcept override {
        pulse_us_ = pulse_us;
        disabled_ = false;
    }
    void disable() noexcept override { disabled_ = true; }
    std::uint16_t pulse_us_{0U};
    bool disabled_{false};
};

class TestEncoders final : public r2::hal::EncoderBank {
public:
    r2::hal::EncoderSnapshot snapshot() noexcept override { return sample_; }
    r2::hal::EncoderSnapshot sample_{};
};

class TestImu final : public r2::hal::ImuDevice {
public:
    r2::hal::ImuSample sample() noexcept override { return sample_; }
    r2::hal::ImuSample sample_{};
};

class TestBattery final : public r2::hal::BatteryMonitor {
public:
    r2::hal::BatterySample sample() noexcept override { return sample_; }
    r2::hal::BatterySample sample_{};
};

class TestEstop final : public r2::hal::EmergencyStopInput {
public:
    bool asserted() const noexcept override { return asserted_; }
    bool asserted_{false};
};

class TestWatchdog final : public r2::hal::IndependentWatchdog {
public:
    void service() noexcept override { ++services_; }
    bool healthy() noexcept override { return healthy_; }
    std::uint32_t services_{0U};
    bool healthy_{true};
};

class TestSupply final : public r2::hal::SupplyMonitor {
public:
    bool stable() noexcept override { return stable_; }
    bool stable_{true};
};

class TestTransport final : public r2::hal::Transport {
public:
    void push(const r2::protocol::EncodedFrame& frame) noexcept {
        if (count_ < queue_.size()) {
            queue_[count_++] = frame;
        }
    }
    void clear() noexcept {
        count_ = 0U;
        read_index_ = 0U;
    }
    std::size_t read(std::uint8_t* destination, const std::size_t capacity) noexcept override {
        if (read_index_ >= count_) {
            return 0U;
        }
        const r2::protocol::EncodedFrame& frame = queue_[read_index_++];
        if (frame.length == 0U || frame.length > capacity) {
            return 0U;
        }
        std::memcpy(destination, frame.bytes.data(), frame.length);
        return frame.length;
    }
    bool write(const std::uint8_t*, const std::size_t) noexcept override { return true; }
    std::array<r2::protocol::EncodedFrame, 8> queue_{};
    std::size_t count_{0U};
    std::size_t read_index_{0U};
};

[[nodiscard]] inline r2::hal::BatterySample healthy_battery() noexcept {
    r2::hal::BatterySample battery{};
    battery.voltage_v = 12.0F;
    battery.current_a = 1.0F;
    battery.temperature_c = 25.0F;
    battery.captured_at_us = 0U;
    battery.voltage_valid = true;
    battery.current_valid = true;
    battery.temperature_valid = true;
    return battery;
}

[[nodiscard]] inline r2::hal::ImuSample healthy_imu() noexcept {
    r2::hal::ImuSample imu{};
    imu.acceleration_mps2[2] = 9.81F;
    imu.temperature_c = 25.0F;
    imu.valid = true;
    return imu;
}

[[nodiscard]] inline r2::application::PlatformConfiguration calibrated_platform() noexcept {
    r2::application::PlatformConfiguration platform{};
    platform.schema = r2::application::kConfigurationSchema;
    platform.calibrated = true;
    platform.generation = 1U;
    platform.wheelbase_m = 0.25F;
    platform.rear_track_m = 0.20F;
    platform.wheel_radius_m = 0.05F;
    platform.maximum_steering_angle_rad = 0.5F;
    platform.maximum_speed_mps = 2.0F;
    platform.maximum_acceleration_mps2 = 2.0F;
    platform.maximum_deceleration_mps2 = 3.0F;
    platform.maximum_jerk_mps3 = 10.0F;
    platform.maximum_steering_rate_rad_s = 5.0F;
    platform.battery_divider_ratio = 2.0F;
    platform.servo_minimum_us = 1'000U;
    platform.servo_center_us = 1'500U;
    platform.servo_maximum_us = 2'000U;
    platform.left_encoder_counts_per_revolution = 1'000U;
    platform.right_encoder_counts_per_revolution = 1'000U;
    platform.command_timeout_ms = 100U;
    // Simple proportional + feed-forward wheel gains so a nonzero body command
    // yields a nonzero duty in the happy-path assertion.
    platform.wheel_gains.left = platform.wheel_gains.right = {1.0, 0.0, 0.0, 1.0, 0.0};
    platform.left_starting_effort = platform.right_starting_effort = 0.02F;
    return platform;
}

[[nodiscard]] inline r2::application::ApplicationConfig make_config(
    const r2::application::PlatformConfiguration& platform) noexcept {
    r2::application::ApplicationConfig config{};
    config.platform = platform;
    config.thresholds = r2::application::default_thresholds();
    return config;
}

inline void put_u32_le(std::uint8_t* out, const std::uint32_t value) noexcept {
    for (std::size_t index = 0U; index < 4U; ++index) {
        out[index] = static_cast<std::uint8_t>(value >> (index * 8U));
    }
}

inline void put_f32_le(std::uint8_t* out, const float value) noexcept {
    std::uint32_t raw = 0U;
    std::memcpy(&raw, &value, sizeof(raw));
    put_u32_le(out, raw);
}

[[nodiscard]] inline r2::protocol::EncodedFrame make_motion_frame(
    const std::array<std::uint8_t, r2::protocol::kMacKeySize>& key,
    const std::uint32_t sequence,
    const std::uint64_t source_time_us,
    const float velocity,
    const float curvature,
    const std::uint8_t mode,
    const bool authenticate,
    const float acceleration_limit = 0.0F,
    const float jerk_limit = 0.0F) noexcept {
    r2::protocol::Frame frame{};
    frame.type = r2::protocol::MessageType::motion_command;
    frame.sequence = sequence;
    frame.source_time_us = source_time_us;
    std::array<std::uint8_t, r2::application::kMotionCommandPayloadBytes> payload{};
    put_u32_le(&payload[0], sequence);       // command_id
    put_u32_le(&payload[4], 100'000U);       // valid_for_us (100 ms)
    put_f32_le(&payload[8], velocity);
    put_f32_le(&payload[12], curvature);
    put_f32_le(&payload[16], acceleration_limit);
    put_f32_le(&payload[20], jerk_limit);
    payload[24] = mode;
    frame.payload_length = static_cast<std::uint16_t>(payload.size());
    std::memcpy(frame.payload.data(), payload.data(), payload.size());
    r2::protocol::EncodedFrame encoded{};
    if (authenticate) {
        (void)r2::protocol::encode_authenticated(frame, key, encoded);
    } else {
        (void)r2::protocol::encode(frame, encoded);
    }
    return encoded;
}

[[nodiscard]] inline r2::protocol::EncodedFrame make_control_frame(
    const std::array<std::uint8_t, r2::protocol::kMacKeySize>& key,
    const r2::protocol::MessageType type,
    const std::uint32_t sequence,
    const std::uint64_t source_time_us) noexcept {
    r2::protocol::Frame frame{};
    frame.type = type;
    frame.sequence = sequence;
    frame.source_time_us = source_time_us;
    frame.payload_length = 0U;
    r2::protocol::EncodedFrame encoded{};
    (void)r2::protocol::encode_authenticated(frame, key, encoded);
    return encoded;
}

}  // namespace app_test
