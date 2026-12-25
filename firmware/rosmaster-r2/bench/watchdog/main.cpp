// Watchdog bench image (Snapper), for R2-RS-014: does the independent watchdog really
// reset a hung board, and how fast?
//
// It uses the driving firmware's clock, hardware setup and watchdog driver, with motors
// and steering locked (snapper_hal.hpp). It has no motor or servo command. On one
// authenticated command it stops everything, interrupts included, until the watchdog
// resets the board. It never runs the control loop.

#include "hang_test.hpp"

#include "link.hpp"
#include "snapper_hal.hpp"

#include "r2/drivers/clock_tree.hpp"
#include "r2/drivers/device_store.hpp"
#include "r2/drivers/uart.hpp"
#include "r2/protocol/mac.hpp"
#include "r2/protocol/session.hpp"

#include <array>
#include <cstdint>

extern "C" const std::uint8_t lab_flash_end[];

namespace {

namespace reg = r2::drivers::reg;

constexpr std::uint32_t kReportMs = 50U;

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

[[nodiscard]] std::uint32_t uptime_ms() {
    return static_cast<std::uint32_t>(g_hal.clock().now_us() / 1'000U);
}

// The transmit interrupt switches itself off when its queue is empty.
[[nodiscard]] bool sending() {
    return (g_bus.read(reg::kUsart1 + reg::kUsartCr1) & (1U << 7U)) != 0U;
}

}  // namespace

extern "C" void SysTick_Handler() { g_hal.on_millisecond(); }
extern "C" void USART1_IRQHandler() { g_uart.on_interrupt(); }

extern "C" int r2_app_main() {
    g_hal.hold_motors_off();
    // Before the watchdog driver clears it.
    const bool watchdog_reset = (g_bus.read(reg::kRccStatus) & (1U << 29U)) != 0U;

    r2::protocol::SessionIdentity identity;
    identity.version =
        (LAB_VERSION_MAJOR << 16U) | (LAB_VERSION_MINOR << 8U) | LAB_VERSION_PATCH;
    identity.features = watchdog_bench::kFeature;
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

    static snapper::Link<r2::drivers::UartStm32<r2::drivers::Mmio>> link{g_uart, identity};
    static watchdog_bench::HangTest test{link, watchdog_reset};
    auto& watchdog = g_hal.bundle(link).watchdog;

    std::uint32_t reported = 0U;
    for (;;) {
        watchdog.service();
        link.poll(test);
        const std::uint32_t now = uptime_ms();
        if (test.requested(now)) {
            while (sending()) {
                watchdog.service();
            }
            const std::uint32_t sent = uptime_ms();
            while (uptime_ms() - sent < 2U) {  // the last byte leaves the port
            }
            watchdog.service();
            __asm volatile("cpsid i" ::: "memory");
            halt();
        }
        if (now - reported >= kReportMs) {
            reported = now;
            (void)test.report(now);
        }
        __asm volatile("wfi");
    }
}
