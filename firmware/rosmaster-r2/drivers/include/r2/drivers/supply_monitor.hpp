#pragma once

// The MCU's own 3.3 V supply, through its built-in voltage detector (PVD) at the
// highest threshold, about 2.9 V. The detector's edge flag stays set, so a dip
// between two control cycles counts too.
//
// It says nothing about the motor, servo or 5 V supplies. The board measures only the
// battery (battery.hpp).

#include "r2/drivers/stm32f103_registers.hpp"
#include "r2/hal/interfaces.hpp"

#include <cstdint>

namespace r2::drivers {

template <class Bus>
class SupplyMonitorStm32 final : public hal::SupplyMonitor {
public:
    explicit SupplyMonitorStm32(Bus& bus) noexcept : bus_(bus) {}

    void initialize() noexcept {
        modify(bus_, reg::kApb1Enable, 0U, 1U << 28U);  // PWR
        (void)bus_.read(reg::kApb1Enable);
        modify(bus_, reg::kPowerControl, 0U, kDetector);
        // The flag needs the line unmasked. The interrupt itself stays off in the NVIC.
        modify(bus_, reg::kExti + reg::kExtiImr, 0U, kLine);
        modify(bus_, reg::kExti + reg::kExtiRtsr, 0U, kLine);  // rises when the supply falls
        bus_.write(reg::kExti + reg::kExtiPr, kLine);
    }

    // Also false when the detector is not set up. One dip counts until a reset.
    [[nodiscard]] bool stable() noexcept override {
        return (bus_.read(reg::kPowerControl) & kDetector) == kDetector &&
               (bus_.read(reg::kExti + reg::kExtiImr) & kLine) != 0U &&
               (bus_.read(reg::kExti + reg::kExtiRtsr) & kLine) != 0U &&
               (bus_.read(reg::kPowerStatus) & kBelow) == 0U &&
               (bus_.read(reg::kExti + reg::kExtiPr) & kLine) == 0U;
    }

private:
    static constexpr std::uint32_t kDetector = 7U << 5U | 1U << 4U;  // 2.9 V, on
    static constexpr std::uint32_t kBelow = 1U << 2U;
    static constexpr std::uint32_t kLine = 1U << 16U;

    Bus& bus_;
};

}  // namespace r2::drivers
