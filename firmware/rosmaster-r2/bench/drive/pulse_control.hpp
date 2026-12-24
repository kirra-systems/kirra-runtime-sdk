#pragma once

// Wheels-up bench rules: one actuator at a time, small, and always timed.
//
// These limits are compiled in. The host can ask for less but never for more.
// The deadline runs in the 1 ms SysTick interrupt, so an actuator still stops
// if the main loop stalls.

#include "r2/hal/interfaces.hpp"

#include <cstddef>
#include <cstdint>
#include <cstring>

namespace drive_bench {

// The stock firmware never drives below 444 permille, and on the stand the R2
// started turning at about 470. This leaves a little room above that.
inline constexpr std::int32_t kMaximumMotorPermille = 550;
inline constexpr std::int32_t kMinimumServoUs = 1'200;
inline constexpr std::int32_t kMaximumServoUs = 1'800;
inline constexpr std::uint16_t kMinimumDurationMs = 20U;
inline constexpr std::uint16_t kMaximumDurationMs = 1'000U;

enum class Target : std::uint8_t { none = 0U, m1 = 1U, m4 = 2U, s1 = 3U, s2 = 4U, s3 = 5U, s4 = 6U };
enum class Result : std::uint8_t { accepted = 0U, malformed = 1U, out_of_limits = 2U, busy = 3U, locked = 4U };

struct Pulse {
    Target target{Target::none};
    std::int16_t value{0};  // permille for motors, microseconds for servos
    std::uint16_t duration_ms{0U};
};

// "BPR1", target, 0, value i16, duration u16, 0, 0. Exact length, zero padding.
inline constexpr std::size_t kPulseBytes = 12U;

[[nodiscard]] inline bool parse(const std::uint8_t* data, const std::size_t length,
                                Pulse& out) noexcept {
    if (length != kPulseBytes || std::memcmp(data, "BPR1", 4U) != 0 || data[4] > 6U ||
        data[5] != 0U || data[10] != 0U || data[11] != 0U) {
        return false;
    }
    out.target = static_cast<Target>(data[4]);
    out.value = static_cast<std::int16_t>(static_cast<std::uint16_t>(data[6] | (data[7] << 8U)));
    out.duration_ms = static_cast<std::uint16_t>(data[8] | (data[9] << 8U));
    return true;
}

// Servo needs select(), running(), set_pulse_us() and disable().
template <class Servo>
class PulseControl {
public:
    PulseControl(r2::hal::MotorBridge& motors, Servo& servo) noexcept : motors_(motors), servo_(servo) {}

    // Call with interrupts masked.
    [[nodiscard]] Result start(const Pulse& pulse) noexcept {
        if (pulse.target == Target::none) {
            stop();
            return Result::accepted;
        }
        if (locked_) {
            return Result::locked;
        }
        const bool motor = pulse.target == Target::m1 || pulse.target == Target::m4;
        const std::int32_t value = pulse.value;
        const bool in_range = motor ? value >= -kMaximumMotorPermille &&
                                          value <= kMaximumMotorPermille
                                    : value >= kMinimumServoUs && value <= kMaximumServoUs;
        if (!in_range || pulse.duration_ms < kMinimumDurationMs ||
            pulse.duration_ms > kMaximumDurationMs) {
            stop();
            return Result::out_of_limits;
        }
        if (pulse.target != active_) {
            stop();
            if (servo_.running()) {
                return Result::busy;  // the last servo frame is still finishing
            }
        }
        if (motor) {
            const auto duty = static_cast<std::int16_t>(value * 32'767 / 1'000);
            const std::int16_t zero = 0;
            motors_.set_duty_q15(pulse.target == Target::m1 ? duty : zero,
                                 pulse.target == Target::m4 ? duty : zero);
        } else {
            if (active_ == Target::none &&
                !servo_.select(static_cast<unsigned>(pulse.target) - 2U)) {
                return Result::busy;
            }
            servo_.set_pulse_us(static_cast<std::uint16_t>(value));
        }
        active_ = pulse.target;
        remaining_ms_ = pulse.duration_ms;
        return Result::accepted;
    }

    void stop() noexcept {
        motors_.disable();
        servo_.disable();
        active_ = Target::none;
        remaining_ms_ = 0U;
    }

    // The stop key was pressed: nothing runs again until the board is reset.
    void lock() noexcept {
        if (!locked_) {
            locked_ = true;
            stop();
        }
    }

    void on_millisecond() noexcept {
        if (active_ != Target::none && --remaining_ms_ == 0U) {
            stop();
        }
    }

    [[nodiscard]] Target active() const noexcept { return active_; }
    [[nodiscard]] std::uint16_t remaining_ms() const noexcept { return remaining_ms_; }

private:
    r2::hal::MotorBridge& motors_;
    Servo& servo_;
    Target active_{Target::none};
    std::uint16_t remaining_ms_{0U};
    bool locked_{false};
};

}  // namespace drive_bench
