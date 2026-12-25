// Snapper driving firmware, first stage: the control loop, safety manager and
// authenticated link on real sensors, with motors and steering locked (see
// snapper_hal.hpp).
//
// The calibration comes from its flash pages (calibration.py writes them). Without
// a valid record the safety manager latches configuration_invalid and refuses to
// arm.

#include "link.hpp"
#include "snapper_hal.hpp"

#include "r2/application/configuration.hpp"
#include "r2/application/control_loop.hpp"
#include "r2/application/heartbeat.hpp"
#include "r2/application/runner.hpp"
#include "r2/application/status_led_stm32.hpp"
#include "r2/drivers/clock_tree.hpp"
#include "r2/drivers/device_store.hpp"
#include "r2/drivers/uart.hpp"
#include "r2/protocol/mac.hpp"
#include "r2/protocol/session.hpp"

#include <array>
#include <cstddef>
#include <cstdint>

// Linker symbol just after the last byte of this image.
extern "C" const std::uint8_t lab_flash_end[];

namespace {

constexpr std::uint64_t kSettlePollUs = 5'000U;
constexpr std::uint64_t kCycleUs = 10'000U;  // 100 Hz
constexpr std::uint32_t kReportCycles = 10U;
constexpr std::uint32_t kImuCycles = 2U;  // 50 Hz, never in a report's cycle
constexpr std::uint32_t kBlinkCycles = 50U;

r2::drivers::Mmio g_bus;
snapper::Hal<r2::drivers::Mmio> g_hal{g_bus, r2::drivers::kCoreClockHz,
                                      r2::drivers::kApb1ClockHz};
r2::drivers::UartStm32<r2::drivers::Mmio> g_uart{g_bus};

[[noreturn]] void halt() {
    for (;;) {
    }
}

[[nodiscard]] std::array<std::uint8_t, 32U> image_digest() {
    namespace crypto = r2::protocol::internal;
    constexpr std::uintptr_t kStart = 0x0800'0000U;
    crypto::Sha256Ctx context{};
    crypto::sha256_init(context);
    crypto::sha256_update(context, reinterpret_cast<const std::uint8_t*>(kStart),
                          reinterpret_cast<std::uintptr_t>(lab_flash_end) - kStart);
    return crypto::sha256_finalize(context);
}

// The SysTick interrupt ends each wait.
void wait_until(const std::uint64_t time_us) {
    while (g_hal.clock().now_us() < time_us) {
        __asm volatile("wfi");
    }
}

}  // namespace

extern "C" void SysTick_Handler() { g_hal.on_millisecond(); }
extern "C" void USART1_IRQHandler() { g_uart.on_interrupt(); }

extern "C" int r2_app_main() {
    g_hal.hold_motors_off();

    // Without a key or a fresh boot number the board runs but accepts no session.
    r2::protocol::SessionIdentity identity;
    identity.version =
        (LAB_VERSION_MAJOR << 16U) | (LAB_VERSION_MINOR << 8U) | LAB_VERSION_PATCH;
    if (r2::drivers::read_device_key(g_bus, identity.device_key)) {
        identity.boot = r2::drivers::reserve_boot(g_bus);
    }
    if (!r2::drivers::start_core_clock(g_bus)) {
        halt();
    }
    identity.image_digest = image_digest();
    if (!g_hal.initialize()) {
        halt();
    }
    g_uart.initialize(r2::drivers::kCoreClockHz);
    r2::application::status_led_init();

    std::uint64_t next = 0U;
    while (!g_hal.settled()) {
        next += kSettlePollUs;
        wait_until(next);
    }

    static snapper::Link<r2::drivers::UartStm32<r2::drivers::Mmio>> link{g_uart, identity};
    static r2::application::ApplicationConfig config;
    r2::drivers::ReadOnlyFlash<r2::drivers::Mmio> flash{g_bus};
    const r2::application::ConfigurationStore store{
        flash, {r2::drivers::kCalibrationA, r2::drivers::kCalibrationB}};
    if (store.load(config.platform) && config.platform.calibrated) {
        g_hal.set_battery_divider(config.platform.battery_divider_ratio);
    }
    config.thresholds = r2::application::default_thresholds();
    config.actuation_locked = !r2::hal::kSnapperHarness.actuation_enabled;
    static r2::application::Application app{g_hal.bundle(link), config};
    app.initialize();

    r2::application::RunnerState runner;
    next = g_hal.clock().now_us();
    for (std::uint32_t cycle = 0U;; ++cycle) {
        link.poll(app);
        r2::application::run_cycle(app, g_hal.clock(), runner,
                                   static_cast<double>(kCycleUs) / 1'000'000.0);
        g_hal.sound_alerts(app);
        if (cycle % kReportCycles == 0U) {
            app.send_robot_state();
        }
        if (cycle % kImuCycles == 1U) {
            app.send_imu();
        }
        r2::application::status_led_write(r2::application::heartbeat_on(cycle, kBlinkCycles));
        next += kCycleUs;
        wait_until(next);
    }
}
