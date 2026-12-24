// Snapper driving firmware, first stage: the control loop and safety manager on
// real sensors, with motors and steering locked (see snapper_hal.hpp).
//
// The configuration is the uncalibrated factory default, so the safety manager
// also latches configuration_invalid and refuses to arm.

#include "snapper_hal.hpp"

#include "r2/application/configuration.hpp"
#include "r2/application/control_loop.hpp"
#include "r2/application/heartbeat.hpp"
#include "r2/application/runner.hpp"
#include "r2/application/status_led_stm32.hpp"

#include <cstdint>

// Read by a debugger and the emulator test. The serial link does not report yet.
struct SnapperStatus {
    std::uint32_t cycles;
    std::uint32_t state;
    std::uint32_t active_faults;
    std::uint32_t latched_faults;
};
extern "C" {
volatile SnapperStatus g_snapper_status;
}

namespace {

constexpr std::uint32_t kClockHz = 8'000'000U;  // HSI, not the PLL
constexpr std::uint64_t kSettlePollUs = 5'000U;
constexpr std::uint64_t kCycleUs = 10'000U;  // 100 Hz
constexpr std::uint32_t kBlinkCycles = 50U;

r2::drivers::Mmio g_bus;
snapper::Hal<r2::drivers::Mmio> g_hal{g_bus, kClockHz};

// The SysTick interrupt ends each wait.
void wait_until(const std::uint64_t time_us) {
    while (g_hal.clock().now_us() < time_us) {
        __asm volatile("wfi");
    }
}

}  // namespace

extern "C" void SysTick_Handler() { g_hal.on_millisecond(); }

extern "C" int r2_app_main() {
    if (!g_hal.initialize()) {
        for (;;) {
        }
    }
    r2::application::status_led_init();

    std::uint64_t next = 0U;
    while (!g_hal.settled()) {
        next += kSettlePollUs;
        wait_until(next);
    }

    static r2::application::ApplicationConfig config;
    config.platform = r2::application::factory_defaults();
    config.thresholds = r2::application::default_thresholds();
    static r2::application::Application app{g_hal.bundle(), config};
    app.initialize();

    r2::application::RunnerState runner;
    next = g_hal.clock().now_us();
    for (std::uint32_t cycle = 0U;; ++cycle) {
        r2::application::run_cycle(app, g_hal.clock(), runner,
                                   static_cast<double>(kCycleUs) / 1'000'000.0);
        g_snapper_status.state = static_cast<std::uint32_t>(app.safety_state());
        g_snapper_status.active_faults = static_cast<std::uint32_t>(app.active_faults());
        g_snapper_status.latched_faults = static_cast<std::uint32_t>(app.latched_faults());
        g_snapper_status.cycles = cycle + 1U;
        r2::application::status_led_write(r2::application::heartbeat_on(cycle, kBlinkCycles));
        next += kCycleUs;
        wait_until(next);
    }
}
