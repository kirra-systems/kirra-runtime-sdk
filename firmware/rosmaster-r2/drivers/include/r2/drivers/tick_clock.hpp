#pragma once

// Monotonic clock on the 1 kHz SysTick interrupt. 64-bit, so it does not wrap.

#include "r2/drivers/stm32f103_registers.hpp"
#include "r2/hal/interfaces.hpp"

#include <cstdint>

namespace r2::drivers {

template <class Bus>
class TickClockStm32 final : public hal::MonotonicClock {
public:
    explicit TickClockStm32(Bus& bus, const std::uint32_t start_ms = 0U) noexcept
        : bus_(bus), low_(start_ms) {}

    void start(const std::uint32_t core_clock_hz) noexcept {
        bus_.write(reg::kSysTickLoad, core_clock_hz / 1'000U - 1U);
        bus_.write(reg::kSysTickValue, 0U);
        bus_.write(reg::kSysTickControl, 7U);  // core clock, interrupt, on
    }

    // Call from SysTick_Handler only.
    void on_millisecond() noexcept {
        if (low_ == UINT32_MAX) {
            high_ = high_ + 1U;
        }
        low_ = low_ + 1U;
    }

    [[nodiscard]] std::uint64_t now_us() const noexcept override {
        std::uint32_t high = 0U;
        std::uint32_t low = 0U;
        do {  // the interrupt may land between the two reads
            high = high_;
            low = low_;
        } while (high != high_);
        return ((static_cast<std::uint64_t>(high) << 32U) | low) * 1'000U;
    }

private:
    Bus& bus_;
    volatile std::uint32_t low_;
    volatile std::uint32_t high_{0U};
};

}  // namespace r2::drivers
