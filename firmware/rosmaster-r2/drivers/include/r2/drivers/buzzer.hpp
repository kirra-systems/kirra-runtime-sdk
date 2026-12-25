#pragma once

// Onboard buzzer on PC5, active high, and the beeps it plays.

#include "r2/drivers/stm32f103_registers.hpp"

#include <cstdint>

namespace r2::drivers {

template <class Bus>
class BuzzerStm32 {
public:
    explicit BuzzerStm32(Bus& bus) noexcept : bus_(bus) {}

    void initialize() noexcept {
        modify(bus_, reg::kApb2Enable, 0U, 0x0010U);  // GPIOC
        (void)bus_.read(reg::kApb2Enable);
        write(false);
        modify(bus_, reg::kGpioC + reg::kCrl, 0x00F0'0000U, 0x0020'0000U);
    }

    void write(const bool on) noexcept {
        bus_.write(reg::kGpioC + (on ? reg::kBsrr : reg::kBrr), 1U << 5U);
    }

private:
    Bus& bus_;
};

// Three short beeps for a new fault, and one longer beep every five seconds while
// the battery is low. Call update() once per 10 ms cycle.
class Alerts {
public:
    [[nodiscard]] bool update(const std::uint64_t faults, const bool battery_low) noexcept {
        // Only faults that were not there last cycle, and never cut a signal short.
        if ((faults & ~previous_) != 0U && beeping_ == 0U) {
            beeping_ = kBeepCycles;
        }
        previous_ = faults;
        if (beeping_ > 0U) {
            --beeping_;
            return beeping_ / kPhase % 2U == 0U;
        }
        low_ = battery_low ? (low_ + 1U) % kLowPeriod : 0U;
        return battery_low && low_ >= kLowPeriod - kLowBeep;
    }

private:
    static constexpr std::uint32_t kPhase = 10U;            // 100 ms
    static constexpr std::uint32_t kBeepCycles = 5U * kPhase;  // on off on off on
    static constexpr std::uint32_t kLowPeriod = 500U;
    static constexpr std::uint32_t kLowBeep = 30U;

    std::uint64_t previous_{0U};
    std::uint32_t beeping_{0U};
    std::uint32_t low_{0U};
};

}  // namespace r2::drivers
