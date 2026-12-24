#pragma once

// Battery voltage on PC4 (ADC1 channel 14).
//
// The pin and the 4.03 divider ratio come from running the stock firmware on an
// emulated MCU (docs/HARDWARE_REFERENCE.md). Check the reading against a
// multimeter before using it for a cutoff. The board has no current or battery
// temperature channel.

#include "r2/drivers/stm32f103_registers.hpp"
#include "r2/hal/interfaces.hpp"

#include <cstdint>

namespace r2::drivers {

inline constexpr float kBatteryDividerRatio = 4.03F;

template <class Bus>
class BatteryMonitorStm32 final : public hal::BatteryMonitor {
public:
    BatteryMonitorStm32(Bus& bus, const hal::MonotonicClock& clock,
                        const std::uint32_t apb2_clock_hz,
                        const float divider_ratio = kBatteryDividerRatio) noexcept
        : bus_(bus), clock_(clock), apb2_clock_hz_(apb2_clock_hz), ratio_(divider_ratio) {}

    // False if the ADC does not finish its self-calibration. sample() then
    // stays invalid.
    [[nodiscard]] bool initialize() noexcept {
        modify(bus_, reg::kApb2Enable, 0U, 0x0210U);  // GPIOC, ADC1
        (void)bus_.read(reg::kApb2Enable);
        modify(bus_, reg::kGpioC + reg::kCrl, 0x000F'0000U, 0U);  // PC4 analog
        std::uint32_t divider = 0U;                               // /2, /4, /6, /8
        while (divider < 3U && apb2_clock_hz_ / (2U * (divider + 1U)) > 14'000'000U) {
            ++divider;
        }
        modify(bus_, reg::kRccConfig, 3U << 14U, divider << 14U);
        bus_.write(reg::kAdc1 + reg::kAdcCr1, 0U);
        bus_.write(reg::kAdc1 + reg::kAdcSmpr1, 7U << 12U);  // channel 14, 239.5 cycles
        bus_.write(reg::kAdc1 + reg::kAdcSqr1, 0U);
        bus_.write(reg::kAdc1 + reg::kAdcSqr3, 14U);
        bus_.write(reg::kAdc1 + reg::kAdcCr2, kOn);
        ready_ = calibrate(1U << 3U) && calibrate(1U << 2U);
        if (ready_) {
            start();
        }
        return ready_;
    }

    void set_divider_ratio(const float ratio) noexcept { ratio_ = ratio; }

    // Never waits: returns the newest finished conversion and starts the next.
    [[nodiscard]] hal::BatterySample sample() noexcept override {
        const std::uint64_t now = clock_.now_us();
        if (ready_ && (bus_.read(reg::kAdc1 + reg::kAdcSr) & 2U) != 0U) {
            const std::uint32_t raw = bus_.read(reg::kAdc1 + reg::kAdcDr) & 0xFFFU;
            latest_.voltage_v = static_cast<float>(raw) * (3.3F / 4096.0F) * ratio_;
            latest_.captured_at_us = now;
            // Full scale means the true voltage is unknown.
            latest_.voltage_valid = raw < 0xFFFU;
            start();
        } else if (now - latest_.captured_at_us > kStaleUs) {
            latest_.voltage_valid = false;
        }
        return latest_;
    }

private:
    static constexpr std::uint32_t kOn = 1U;
    static constexpr std::uint64_t kStaleUs = 100'000U;

    [[nodiscard]] bool calibrate(const std::uint32_t bit) noexcept {
        modify(bus_, reg::kAdc1 + reg::kAdcCr2, 0U, bit);
        for (std::uint32_t i = 0U; i < 10'000U; ++i) {
            if ((bus_.read(reg::kAdc1 + reg::kAdcCr2) & bit) == 0U) {
                return true;
            }
        }
        return false;
    }

    void start() noexcept {
        // Software trigger (EXTSEL = SWSTART, EXTTRIG, SWSTART).
        bus_.write(reg::kAdc1 + reg::kAdcCr2, 0x005E'0000U | kOn);
    }

    Bus& bus_;
    const hal::MonotonicClock& clock_;
    std::uint32_t apb2_clock_hz_;
    float ratio_;
    bool ready_{false};
    hal::BatterySample latest_{};
};

}  // namespace r2::drivers
