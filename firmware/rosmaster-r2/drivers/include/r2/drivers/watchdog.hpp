#pragma once

// Independent watchdog, about 250 ms on the nominal 40 kHz LSI. A reset releases
// every motor and servo output. Once started it cannot be stopped.
//
// Its counter cannot be read, so healthy() checks what can be: the settings, the
// oscillator that drives it, and whether it caused the last reset. A cycle that comes
// late is control_deadline_missed.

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
        caused_reset_ = (bus_.read(reg::kRccStatus) & kWatchdogReset) != 0U;
        // Forget the cause, so the next reset clears the fault. Then ask for the
        // oscillator explicitly, so that its ready flag can be relied on.
        modify(bus_, reg::kRccStatus, 0U, kForgetCause);
        modify(bus_, reg::kRccStatus, kForgetCause, kOscillatorOn);
        bus_.write(reg::kIwdg, 0xCCCCU);
        bus_.write(reg::kIwdg, 0x5555U);
        bus_.write(reg::kIwdg + reg::kIwdgPrescaler, kPrescaler);
        bus_.write(reg::kIwdg + reg::kIwdgReload, kReload);
        for (std::uint32_t i = 0U; i < 100'000U; ++i) {
            if (bus_.read(reg::kIwdg + reg::kIwdgStatus) == 0U) {
                service();
                return true;
            }
        }
        return false;
    }

    void service() noexcept override { bus_.write(reg::kIwdg, 0xAAAAU); }

    [[nodiscard]] bool healthy() noexcept override {
        return !caused_reset_ && (bus_.read(reg::kRccStatus) & kOscillatorReady) != 0U &&
               bus_.read(reg::kIwdg + reg::kIwdgPrescaler) == kPrescaler &&
               bus_.read(reg::kIwdg + reg::kIwdgReload) == kReload;
    }

private:
    static constexpr std::uint32_t kPrescaler = 3U;  // LSI / 32
    static constexpr std::uint32_t kReload = 312U;
    static constexpr std::uint32_t kOscillatorOn = 1U << 0U;
    static constexpr std::uint32_t kOscillatorReady = 1U << 1U;
    static constexpr std::uint32_t kForgetCause = 1U << 24U;
    static constexpr std::uint32_t kWatchdogReset = 1U << 29U;

    Bus& bus_;
    bool caused_reset_{false};
};

}  // namespace r2::drivers
