#pragma once

// 64 MHz core clock from the internal oscillator (HSI / 2 x 16). It needs no
// crystal, so it does not depend on what this board revision fits. An
// authenticated frame costs too much at the 8 MHz reset clock for a 10 ms cycle.

#include "r2/drivers/stm32f103_registers.hpp"

#include <cstdint>

namespace r2::drivers {

inline constexpr std::uint32_t kCoreClockHz = 64'000'000U;  // AHB, APB2 and all timers
inline constexpr std::uint32_t kApb1ClockHz = 32'000'000U;

// Call once, from reset clocks. False leaves the core on the 8 MHz oscillator.
template <class Bus>
[[nodiscard]] bool start_core_clock(Bus& bus) noexcept {
    constexpr std::uint32_t kPllOn = 1U << 24U;
    constexpr std::uint32_t kPllReady = 1U << 25U;
    const auto wait = [&bus](const std::uintptr_t address, const std::uint32_t mask,
                             const std::uint32_t expected) {
        for (std::uint32_t i = 0U; i < 100'000U; ++i) {
            if ((bus.read(address) & mask) == expected) {
                return true;
            }
        }
        return false;
    };
    bus.write(reg::kFlash + reg::kFlashAcr, 0x12U);  // prefetch, two wait states
    // PLL source HSI/2, x16, APB1 divided by 2.
    modify(bus, reg::kRccConfig, 0x003F'3FF0U, (0xFU << 18U) | (4U << 8U));
    modify(bus, reg::kRccControl, 0U, kPllOn);
    if (!wait(reg::kRccControl, kPllReady, kPllReady)) {
        return false;
    }
    modify(bus, reg::kRccConfig, 3U, 2U);
    return wait(reg::kRccConfig, 0x0CU, 0x08U);
}

}  // namespace r2::drivers
