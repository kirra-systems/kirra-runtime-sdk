#pragma once
#include <cstdint>

namespace uart_bench {
// STM32F103RC, RM0008. Default USART1 mapping, 8 MHz reset clock, 115200 8N1.
constexpr std::uintptr_t cfgr = 0x40021004, apb2enr = 0x40021018;
constexpr std::uintptr_t mapr = 0x40010004, gpioa_crh = 0x40010804;
constexpr std::uintptr_t sr = 0x40013800, dr = sr + 4, brr = sr + 8;
constexpr std::uintptr_t cr1 = sr + 12, cr2 = sr + 16, cr3 = sr + 20;
struct Mmio {
    std::uint32_t read(std::uintptr_t a) const noexcept {
        return *reinterpret_cast<volatile std::uint32_t*>(a);
    }
    void write(std::uintptr_t a, std::uint32_t v) const noexcept {
        *reinterpret_cast<volatile std::uint32_t*>(a) = v;
    }
};
template<class Bus> bool init(Bus& bus) {
    // SW/SWS = HSI, AHB and APB2 undivided. Reject any other clock setup.
    if ((bus.read(cfgr) & 0x38ffU) != 0U) return false;
    constexpr unsigned clocks = (1U << 14) | (1U << 2) | 1U;
    bus.write(apb2enr, bus.read(apb2enr) | clocks);
    (void)bus.read(apb2enr); // clock enable readback before peripheral access
    if ((bus.read(mapr) & (1U << 2)) != 0U) return false;
    bus.write(cr1, 0U);
    // Preserve PA8 and PA11..15. PA9 = AF push-pull 2 MHz, PA10 = floating input.
    bus.write(gpioa_crh, (bus.read(gpioa_crh) & ~0xff0U) | 0x4a0U);
    bus.write(cr2, 0U);
    bus.write(cr3, 0U);
    bus.write(brr, (8000000U + 115200U / 2U) / 115200U);
    bus.write(cr1, (1U << 13) | (1U << 3) | (1U << 2)); // UE, TE, RE
    return true;
}
enum class Rx { empty, error, byte };
template<class Bus> Rx try_read(Bus& bus, std::uint8_t& value) {
    const auto status = bus.read(sr);
    if ((status & 0x0fU) != 0U) {  // PE, FE, NE, ORE: clear by SR then DR
        (void)bus.read(dr);
        return Rx::error;
    }
    if ((status & (1U << 5)) == 0U) return Rx::empty;
    value = static_cast<std::uint8_t>(bus.read(dr) & 0xffU);
    return Rx::byte;
}
template<class Bus> bool try_write(Bus& bus, std::uint8_t value) {
    if ((bus.read(sr) & (1U << 7)) == 0U) return false;
    bus.write(dr, value);
    return true;
}
// One outstanding diagnostic reply; never pass UART input to Application.
template<class Bus> void poll(Bus& bus, bool& pending_reply) {
    if (!pending_reply) {
        std::uint8_t value = 0;
        pending_reply = try_read(bus, value) == Rx::byte && value == '?';
    }
    if (pending_reply && try_write(bus, 'U')) pending_reply = false;
}
} // namespace uart_bench
