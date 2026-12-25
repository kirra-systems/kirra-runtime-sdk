#pragma once

// One hobby-servo output on S1..S4 (PC3..PC0), timed by TIM7 at 50 Hz.
//
// The R2 steering connector is not identified yet, so the output is chosen at
// run time and only the chosen pin is ever driven. TIM7 has no compare channel:
// its interrupt alternates between the pulse and the rest of the frame.

#include "r2/drivers/stm32f103_registers.hpp"
#include "r2/hal/interfaces.hpp"

#include <algorithm>
#include <cstdint>

namespace r2::drivers {

struct ServoLimits {
    std::uint16_t minimum_us;
    std::uint16_t maximum_us;
};

template <class Bus>
class ServoStm32 final : public hal::SteeringActuator {
public:
    ServoStm32(Bus& bus, const std::uint32_t timer_clock_hz, const ServoLimits limits) noexcept
        : bus_(bus), prescaler_(timer_clock_hz / 1'000'000U - 1U), limits_(limits) {}

    void initialize() noexcept {
        modify(bus_, reg::kApb2Enable, 0U, 0x0010U);  // GPIOC
        modify(bus_, reg::kApb1Enable, 0U, 0x0020U);  // TIM7
        (void)bus_.read(reg::kApb1Enable);
        bus_.write(reg::kTim7 + reg::kCr1, 0U);
        bus_.write(reg::kTim7 + reg::kDier, 1U);
        bus_.write(reg::kNvicEnable1, 1U << (55U - 32U));
    }

    // Select S1..S4 (1..4). Refused while a pulse train is running.
    [[nodiscard]] bool select(const unsigned output) noexcept {
        if (output < 1U || output > 4U || running_) {
            return false;
        }
        pin_ = 4U - output;  // S1=PC3 ... S4=PC0
        bus_.write(reg::kGpioC + reg::kBrr, 1U << pin_);
        modify(bus_, reg::kGpioC + reg::kCrl, 0xFU << (4U * pin_), 0x2U << (4U * pin_));
        selected_ = true;
        return true;
    }

    void set_pulse_us(const std::uint16_t pulse_us) noexcept override {
        if (!selected_) {
            return;
        }
        pulse_ = std::clamp(pulse_us, limits_.minimum_us, limits_.maximum_us);
        if (running_) {
            return;  // the next frame picks it up
        }
        running_ = true;
        high_ = false;
        bus_.write(reg::kTim7 + reg::kPsc, prescaler_);
        bus_.write(reg::kTim7 + reg::kArr, 99U);
        bus_.write(reg::kTim7 + reg::kEgr, 1U);
        bus_.write(reg::kTim7 + reg::kSr, 0U);
        bus_.write(reg::kTim7 + reg::kCr1, 1U);
    }

    // Lets a pulse in progress finish, so the servo never sees a short one.
    void disable() noexcept override { pulse_ = 0U; }

    [[nodiscard]] bool running() const noexcept { return running_; }

    void on_timer_interrupt() noexcept {
        bus_.write(reg::kTim7 + reg::kSr, 0U);
        if (high_) {
            bus_.write(reg::kGpioC + reg::kBrr, 1U << pin_);
            bus_.write(reg::kTim7 + reg::kArr, kFrameUs - sent_ - 1U);
            high_ = false;
        } else if (pulse_ != 0U) {
            sent_ = pulse_;
            bus_.write(reg::kGpioC + reg::kBsrr, 1U << pin_);
            bus_.write(reg::kTim7 + reg::kArr, sent_ - 1U);
            high_ = true;
        } else {
            bus_.write(reg::kTim7 + reg::kCr1, 0U);
            running_ = false;
        }
    }

private:
    static constexpr std::uint32_t kFrameUs = 20'000U;

    Bus& bus_;
    std::uint32_t prescaler_;
    ServoLimits limits_;
    std::uint32_t pin_{0U};
    std::uint32_t sent_{0U};
    volatile std::uint16_t pulse_{0U};
    volatile bool running_{false};
    bool high_{false};
    bool selected_{false};
};

}  // namespace r2::drivers
