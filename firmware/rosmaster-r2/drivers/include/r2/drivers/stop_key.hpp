#pragma once

// Emergency stop input on the board's user key (PD2, closes to ground).
//
// This is a software stop: it asks the firmware to release the motors and does
// not cut their power. Pressing it asserts the stop, and it stays asserted until
// the board is reset. A broken key cannot be detected.

#include "r2/drivers/stm32f103_registers.hpp"
#include "r2/hal/interfaces.hpp"

#include <cstdint>

namespace r2::drivers {

template <class Bus>
class StopKeyStm32 final : public hal::EmergencyStopInput {
public:
    explicit StopKeyStm32(Bus& bus) noexcept : bus_(bus) {}

    void initialize() noexcept {
        modify(bus_, reg::kApb2Enable, 0U, 0x0020U);  // GPIOD
        (void)bus_.read(reg::kApb2Enable);
        bus_.write(reg::kGpioD + reg::kBsrr, 1U << 2U);  // pull up, not down
        modify(bus_, reg::kGpioD + reg::kCrl, 0x0000'0F00U, 0x0000'0800U);
    }

    // Call every millisecond. Three equal readings filter contact noise.
    void on_millisecond() noexcept {
        if ((bus_.read(reg::kGpioD + reg::kIdr) & (1U << 2U)) != 0U) {
            low_reads_ = 0U;
        } else if (++low_reads_ >= 3U) {
            low_reads_ = 3U;
            pressed_ = true;
        }
    }

    [[nodiscard]] bool asserted() const noexcept override { return pressed_; }

private:
    Bus& bus_;
    std::uint8_t low_reads_{0U};
    volatile bool pressed_{false};
};

}  // namespace r2::drivers
