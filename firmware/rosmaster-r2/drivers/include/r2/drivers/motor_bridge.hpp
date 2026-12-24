#pragma once

// Rear-motor H-bridge driver: M1 on TIM8 CH1/CH2 (PC6/PC7), M4 on TIM1
// CH2N/CH3N (PB0/PB1, partial remap).
//
// "Left" is M1 and "right" is M4, matching kUnresolvedR2Harness. The M4 pins
// and both electrical polarities are bench facts still to be confirmed, so a
// positive duty means "drive input A", not "forward". The stock firmware drives
// forward with input B on M1 and input A on M4.
//
// Off means all four inputs are held low by plain GPIO, independent of the
// timers. set_duty_q15() is the only call that hands them to the timers.

#include "r2/drivers/stm32f103_registers.hpp"
#include "r2/hal/interfaces.hpp"

#include <algorithm>
#include <cstdint>

namespace r2::drivers {

template <class Bus>
class MotorBridgeStm32 final : public hal::MotorBridge {
public:
    // maximum_duty_q15 is an absolute cap applied to every request.
    MotorBridgeStm32(Bus& bus, const std::uint32_t timer_clock_hz,
                     const std::int16_t maximum_duty_q15) noexcept
        : bus_(bus),
          period_(timer_clock_hz / kPwmHz),
          maximum_(std::max<std::int32_t>(maximum_duty_q15, 0)) {}

    void initialize() noexcept {
        // AFIO, GPIOB, GPIOC, TIM1, TIM8.
        modify(bus_, reg::kApb2Enable, 0U, 0x2819U);
        (void)bus_.read(reg::kApb2Enable);
        hold_low();
        remap(bus_, 0x0000'00C0U, 0x0000'0040U);  // TIM1 partial remap
        setup_timer(reg::kTim8);
        bus_.write(reg::kTim8 + reg::kCcmr1, 0x6868U);  // CH1, CH2 PWM mode 1
        bus_.write(reg::kTim8 + reg::kCcer, 0x0011U);   // CC1E, CC2E
        setup_timer(reg::kTim1);
        bus_.write(reg::kTim1 + reg::kCcmr1, 0x6800U);  // CH2 PWM mode 1
        bus_.write(reg::kTim1 + reg::kCcmr2, 0x0068U);  // CH3 PWM mode 1
        // Only the N outputs: PA9 is the serial TX pin and must stay with USART1.
        bus_.write(reg::kTim1 + reg::kCcer, 0x0440U);  // CC2NE, CC3NE
        for (const auto timer : {reg::kTim8, reg::kTim1}) {
            bus_.write(timer + reg::kEgr, 1U);
            bus_.write(timer + reg::kCr1, 0x0081U);  // preload, run
        }
    }

    void set_duty_q15(const std::int16_t left, const std::int16_t right) noexcept override {
        const auto left_ticks = ticks(left);
        const auto right_ticks = ticks(right);
        bus_.write(reg::kTim8 + reg::kCcr1, left > 0 ? left_ticks : 0U);
        bus_.write(reg::kTim8 + reg::kCcr2, left < 0 ? left_ticks : 0U);
        bus_.write(reg::kTim1 + reg::kCcr2, right > 0 ? right_ticks : 0U);
        bus_.write(reg::kTim1 + reg::kCcr3, right < 0 ? right_ticks : 0U);
        if (enabled_) {
            return;
        }
        // Load the compare values before the pins see the timers.
        bus_.write(reg::kTim8 + reg::kEgr, 1U);
        bus_.write(reg::kTim1 + reg::kEgr, 1U);
        bus_.write(reg::kTim8 + reg::kBdtr, 0x8000U);
        bus_.write(reg::kTim1 + reg::kBdtr, 0x8000U);
        modify(bus_, reg::kGpioC + reg::kCrl, 0xFF00'0000U, 0xAA00'0000U);
        modify(bus_, reg::kGpioB + reg::kCrl, 0x0000'00FFU, 0x0000'00AAU);
        enabled_ = true;
    }

    void disable() noexcept override {
        hold_low();
        for (const auto timer : {reg::kTim8, reg::kTim1}) {
            bus_.write(timer + reg::kBdtr, 0U);
            bus_.write(timer + reg::kCcr1, 0U);
            bus_.write(timer + reg::kCcr2, 0U);
            bus_.write(timer + reg::kCcr3, 0U);
        }
        enabled_ = false;
    }

    [[nodiscard]] bool output_enabled() const noexcept override { return enabled_; }

private:
    static constexpr std::uint32_t kPwmHz = 20'000U;

    void setup_timer(const std::uintptr_t timer) noexcept {
        bus_.write(timer + reg::kCr1, 0U);
        bus_.write(timer + reg::kBdtr, 0U);
        bus_.write(timer + reg::kPsc, 0U);
        bus_.write(timer + reg::kArr, period_ - 1U);
        bus_.write(timer + reg::kCcr1, 0U);
        bus_.write(timer + reg::kCcr2, 0U);
        bus_.write(timer + reg::kCcr3, 0U);
    }

    // Latch the pins low first, then take them back from the timers.
    void hold_low() noexcept {
        bus_.write(reg::kGpioC + reg::kBrr, 0x00C0U);
        bus_.write(reg::kGpioB + reg::kBrr, 0x0003U);
        modify(bus_, reg::kGpioC + reg::kCrl, 0xFF00'0000U, 0x2200'0000U);
        modify(bus_, reg::kGpioB + reg::kCrl, 0x0000'00FFU, 0x0000'0022U);
    }

    [[nodiscard]] std::uint32_t ticks(const std::int16_t duty) const noexcept {
        const std::int32_t wide = duty;
        const auto magnitude = std::min(wide < 0 ? -wide : wide, maximum_);
        return static_cast<std::uint32_t>(magnitude) * period_ / 32'768U;
    }

    Bus& bus_;
    std::uint32_t period_;
    std::int32_t maximum_;
    bool enabled_{false};
};

}  // namespace r2::drivers
