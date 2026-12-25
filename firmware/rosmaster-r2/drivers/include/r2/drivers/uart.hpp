#pragma once

// USART1 to the Jetson (PA9 TX, PA10 RX), 115200 8N1, interrupt driven.
//
// Each ring has one writer and one reader, one of them the interrupt.

#include "r2/drivers/stm32f103_registers.hpp"

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>

namespace r2::drivers {

template <class Bus>
class UartStm32 {
public:
    static constexpr std::uint32_t kBaud = 115'200U;

    explicit UartStm32(Bus& bus) noexcept : bus_(bus) {}

    void initialize(const std::uint32_t apb2_clock_hz) noexcept {
        modify(bus_, reg::kApb2Enable, 0U, 0x4004U);  // GPIOA, USART1
        (void)bus_.read(reg::kApb2Enable);
        bus_.write(kBase + reg::kUsartCr1, 0U);
        // PA9 alternate push-pull, PA10 floating input.
        modify(bus_, reg::kGpioA + reg::kCrh, 0x0000'0FF0U, 0x0000'04A0U);
        bus_.write(kBase + reg::kUsartCr2, 0U);
        bus_.write(kBase + reg::kUsartCr3, 0U);
        bus_.write(kBase + reg::kUsartBrr, (apb2_clock_hz + kBaud / 2U) / kBaud);
        bus_.write(reg::kNvicEnable1, 1U << 5U);  // interrupt 37
        bus_.write(kBase + reg::kUsartCr1, kEnabled);
    }

    // Call from USART1_IRQHandler.
    void on_interrupt() noexcept {
        const std::uint32_t status = bus_.read(kBase + reg::kUsartSr);
        if ((status & 0x2FU) != 0U) {  // a byte, or an error cleared by the same read
            const auto byte = static_cast<std::uint8_t>(bus_.read(kBase + reg::kUsartDr));
            store((status & 0x0FU) == 0U, byte);
        }
        if ((status & kTxEmpty) != 0U) {
            const std::uint16_t tail = tx_tail_.load(std::memory_order_relaxed);
            if (tail != tx_head_.load(std::memory_order_acquire)) {
                bus_.write(kBase + reg::kUsartDr, tx_[tail]);
                tx_tail_.store(next(tail, tx_.size()), std::memory_order_release);
            } else {
                bus_.write(kBase + reg::kUsartCr1, kEnabled);
            }
        }
    }

    // One received byte. gap means bytes were lost just before it.
    [[nodiscard]] bool read(std::uint8_t& byte, bool& gap) noexcept {
        const std::uint16_t tail = rx_tail_.load(std::memory_order_relaxed);
        if (tail == rx_head_.load(std::memory_order_acquire)) {
            return false;
        }
        byte = static_cast<std::uint8_t>(rx_[tail]);
        gap = (rx_[tail] & kGap) != 0U;
        rx_tail_.store(next(tail, rx_.size()), std::memory_order_release);
        return true;
    }

    // All or nothing: a frame that does not fit is dropped whole.
    [[nodiscard]] bool write(const std::uint8_t* const data, const std::size_t length) noexcept {
        std::uint16_t head = tx_head_.load(std::memory_order_relaxed);
        const std::uint16_t tail = tx_tail_.load(std::memory_order_acquire);
        const std::size_t used = (head + tx_.size() - tail) % tx_.size();
        if (length >= tx_.size() - used) {
            return false;
        }
        for (std::size_t i = 0U; i < length; ++i) {
            tx_[head] = data[i];
            head = next(head, tx_.size());
        }
        tx_head_.store(head, std::memory_order_release);
        // The head is stored first, so an interrupt that clears this bit has either
        // seen it or runs before this write.
        bus_.write(kBase + reg::kUsartCr1, kEnabled | kTxEmpty);
        return true;
    }

private:
    static constexpr std::uintptr_t kBase = reg::kUsart1;
    static constexpr std::uint32_t kTxEmpty = 1U << 7U;
    static constexpr std::uint32_t kEnabled = 0x202CU;  // on, RX, TX, RX interrupt
    static constexpr std::uint16_t kGap = 0x100U;

    [[nodiscard]] static std::uint16_t next(const std::uint16_t at,
                                            const std::size_t size) noexcept {
        return static_cast<std::uint16_t>((at + 1U) % size);
    }

    void store(const bool good, const std::uint8_t byte) noexcept {
        const std::uint16_t head = rx_head_.load(std::memory_order_relaxed);
        const std::uint16_t after = next(head, rx_.size());
        if (!good || after == rx_tail_.load(std::memory_order_acquire)) {
            gap_ = true;
            return;
        }
        rx_[head] = static_cast<std::uint16_t>(byte | (gap_ ? kGap : 0U));
        gap_ = false;
        rx_head_.store(after, std::memory_order_release);
    }

    Bus& bus_;
    std::array<std::uint16_t, 512U> rx_{};
    std::array<std::uint8_t, 768U> tx_{};
    std::atomic<std::uint16_t> rx_head_{0U}, rx_tail_{0U}, tx_head_{0U}, tx_tail_{0U};
    bool gap_{false};  // interrupt only
};

}  // namespace r2::drivers
