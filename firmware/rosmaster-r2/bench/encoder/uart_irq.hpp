#pragma once
#include "uart_bench.hpp"
#include <atomic>
#include <cstdint>

namespace uart_irq {
// The ISR owns head and gap_pending. Only the foreground advances tail.
static_assert(std::atomic<std::uint8_t>::is_always_lock_free);
inline std::atomic<std::uint8_t> head{0}, tail{0};
inline std::uint16_t ring[256]{};
inline bool gap_pending{};
constexpr std::uint16_t gap_before = 0x100;

inline void enable(uart_bench::Mmio& bus) {
    bus.write(0xe000e104U, 1U << 5); // NVIC ISER1, USART1 IRQ 37
    bus.write(uart_bench::cr1, bus.read(uart_bench::cr1) | (1U << 5));
}

inline void receive() {
    uart_bench::Mmio bus;
    std::uint8_t byte{};
    const auto status = uart_bench::try_read(bus, byte);
    if (status == uart_bench::Rx::empty) return;
    const auto pos = head.load(std::memory_order_relaxed);
    const auto next = static_cast<std::uint8_t>(pos + 1U);
    if (status == uart_bench::Rx::error || next == tail.load(std::memory_order_acquire)) {
        gap_pending = true;
        return;
    }
    ring[pos] = byte | (gap_pending ? gap_before : 0U);
    gap_pending = false;
    head.store(next,std::memory_order_release);
}

inline bool pop(std::uint16_t& value) {
    const auto pos = tail.load(std::memory_order_relaxed);
    if (pos == head.load(std::memory_order_acquire)) return false;
    value = ring[pos];
    tail.store(static_cast<std::uint8_t>(pos + 1U),std::memory_order_release);
    return true;
}
}
extern "C" void USART1_IRQHandler() { uart_irq::receive(); }
