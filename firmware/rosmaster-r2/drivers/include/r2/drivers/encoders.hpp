#pragma once

// Rear encoders: M1 on TIM2 (PA15/PB3), M4 on TIM3 (PA6/PA7). Register setup is
// the one the encoder bench image ran on the physical board. Counts increase in
// the direction the stock firmware reports as positive, which is opposite to the
// raw timers.

#include "r2/drivers/stm32f103_registers.hpp"
#include "r2/hal/interfaces.hpp"

#include <cstdint>

namespace r2::drivers {

template <class Bus>
class EncoderBankStm32 final : public hal::EncoderBank {
public:
    // Above 16 MHz the input filter is stretched, to stay near the 10 us it has at
    // 8 MHz.
    EncoderBankStm32(Bus& bus, const hal::MonotonicClock& clock,
                     const std::uint32_t timer_clock_hz = 8'000'000U) noexcept
        : bus_(bus), clock_(clock), fast_(timer_clock_hz > 16'000'000U) {}

    void initialize() noexcept {
        modify(bus_, reg::kApb2Enable, 0U, 0x000DU);  // AFIO, GPIOA, GPIOB
        modify(bus_, reg::kApb1Enable, 0U, 0x0003U);  // TIM2, TIM3
        (void)bus_.read(reg::kApb1Enable);
        remap(bus_, 0x0000'0F00U, 0x0000'0100U);  // TIM2 partial remap 1, TIM3 default
        modify(bus_, reg::kGpioA + reg::kCrh, 0xF000'0000U, 0x4000'0000U);
        modify(bus_, reg::kGpioB + reg::kCrl, 0x0000'F000U, 0x0000'4000U);
        modify(bus_, reg::kGpioA + reg::kCrl, 0xFF00'0000U, 0x4400'0000U);
        for (const auto timer : {reg::kTim2, reg::kTim3}) {
            bus_.write(timer + reg::kCr1, 0U);
            bus_.write(timer + reg::kCcer, 0U);
            bus_.write(timer + reg::kPsc, 0U);
            bus_.write(timer + reg::kArr, 0xFFFFU);
            bus_.write(timer + reg::kCcmr1, fast_ ? 0x01C1U : 0x01A1U);
            bus_.write(timer + reg::kSmcr, 3U);
            bus_.write(timer + reg::kCcer, 0x0011U);
            bus_.write(timer + reg::kEgr, 1U);
            bus_.write(timer + reg::kSr, 0U);
            bus_.write(timer + reg::kCnt, 0U);
            bus_.write(timer + reg::kCr1, fast_ ? 0x0201U : 1U);
        }
    }

    // Call often enough that a wheel moves fewer than 32768 counts in between.
    [[nodiscard]] hal::EncoderSnapshot snapshot() noexcept override {
        hal::EncoderSnapshot result{};
        result.left_delta = advance(reg::kTim2, left_previous_);
        result.right_delta = advance(reg::kTim3, right_previous_);
        left_ += result.left_delta;
        right_ += result.right_delta;
        result.left_count = left_;
        result.right_count = right_;
        result.captured_at_us = clock_.now_us();
        return result;
    }

private:
    [[nodiscard]] std::int32_t advance(const std::uintptr_t timer,
                                       std::uint16_t& previous) noexcept {
        const auto current = static_cast<std::uint16_t>(bus_.read(timer + reg::kCnt));
        const auto raw = static_cast<std::uint16_t>(previous - current);
        previous = current;
        return raw < 0x8000U ? static_cast<std::int32_t>(raw)
                             : static_cast<std::int32_t>(raw) - 0x1'0000;
    }

    Bus& bus_;
    const hal::MonotonicClock& clock_;
    bool fast_;
    std::uint16_t left_previous_{0U};
    std::uint16_t right_previous_{0U};
    std::int64_t left_{0};
    std::int64_t right_{0};
};

}  // namespace r2::drivers
