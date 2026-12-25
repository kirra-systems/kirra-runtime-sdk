#pragma once

// Independent watchdog, about 250 ms on the nominal 40 kHz LSI. A reset releases
// every motor and servo output. Once started it cannot be stopped.

#include "r2/drivers/stm32f103_registers.hpp"
#include "r2/hal/interfaces.hpp"

#include <cstdint>

namespace r2::drivers {

template <class Bus>
class WatchdogStm32 final : public hal::IndependentWatchdog {
public:
    explicit WatchdogStm32(Bus& bus) noexcept : bus_(bus) {}

    // False if the settings never took effect.
    [[nodiscard]] bool start() noexcept {
        bus_.write(reg::kIwdg, 0xCCCCU);
        bus_.write(reg::kIwdg, 0x5555U);
        bus_.write(reg::kIwdg + reg::kIwdgPrescaler, 3U);  // LSI / 32
        bus_.write(reg::kIwdg + reg::kIwdgReload, 312U);
        for (std::uint32_t i = 0U; i < 100'000U; ++i) {
            if (bus_.read(reg::kIwdg + reg::kIwdgStatus) == 0U) {
                service();
                return true;
            }
        }
        return false;
    }

    void service() noexcept override { bus_.write(reg::kIwdg, 0xAAAAU); }

private:
    Bus& bus_;
};

}  // namespace r2::drivers
