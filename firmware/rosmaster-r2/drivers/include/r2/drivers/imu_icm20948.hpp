#pragma once

// ICM-20948 accelerometer and gyroscope on SPI2 (PB12 CS, PB13 SCK, PB14 MISO,
// PB15 MOSI). The magnetometer is not used, so magnetic_field_t stays zero.
//
// Axes are the chip's own. The mounting orientation on the R2 is not measured
// yet (six-face test in docs/HARDWARE_REFERENCE.md).
//
// Nothing here waits for the chip: each sample() call advances the start-up
// sequence or reads one sample. A chip that is missing, wrong, misconfigured or
// frozen reads as invalid and is restarted once a second.

#include "r2/drivers/stm32f103_registers.hpp"
#include "r2/hal/interfaces.hpp"

#include <algorithm>
#include <array>
#include <cstddef>
#include <cstdint>

namespace r2::drivers {

enum class ImuState : std::uint8_t { starting, waking, running, absent, misconfigured, frozen };

template <class Bus>
class ImuIcm20948 final : public hal::ImuDevice {
public:
    static constexpr std::uint8_t kWhoAmI = 0xEAU;

    ImuIcm20948(Bus& bus, const hal::MonotonicClock& clock,
                const std::uint32_t apb1_clock_hz) noexcept
        : bus_(bus), clock_(clock), apb1_clock_hz_(apb1_clock_hz) {}

    void initialize() noexcept {
        modify(bus_, reg::kApb2Enable, 0U, 0x0008U);  // GPIOB
        modify(bus_, reg::kApb1Enable, 0U, 0x4000U);  // SPI2
        (void)bus_.read(reg::kApb1Enable);
        deselect();
        // CS output, SCK and MOSI alternate function, MISO floating input.
        modify(bus_, reg::kGpioB + reg::kCrh, 0xFFFF'0000U, 0xB4B3'0000U);
        std::uint32_t rate = 0U;  // clock / 2^(rate + 1), at most 4.5 MHz
        while (rate < 7U && (apb1_clock_hz_ >> (rate + 1U)) > 4'500'000U) {
            ++rate;
        }
        bus_.write(reg::kSpi2 + reg::kSpiCr2, 0U);
        // Mode 3, master, software chip select, enabled.
        bus_.write(reg::kSpi2 + reg::kSpiCr1, 0x0347U | (rate << 3U));
        restart();
    }

    [[nodiscard]] hal::ImuSample sample() noexcept override {
        const std::uint64_t now = clock_.now_us();
        latest_.valid = false;
        switch (state_) {
            case ImuState::starting:
                if (now - since_ >= 100'000U) {
                    wake(now);
                }
                break;
            case ImuState::waking:
                if (now - since_ >= 50'000U) {
                    configure(now);
                }
                break;
            case ImuState::running:
                measure(now);
                break;
            default:
                if (now - since_ >= 1'000'000U) {
                    restart();
                }
                break;
        }
        return latest_;
    }

    [[nodiscard]] ImuState state() const noexcept { return state_; }
    [[nodiscard]] std::uint8_t who_am_i() const noexcept { return who_am_i_; }

private:
    static constexpr std::uint8_t kBankSelect = 0x7FU;
    // Bank 2: 1.125 kHz, about 50 Hz low-pass, +/-2000 deg/s and +/-16 g. The
    // ranges sit above the safety limits (20 rad/s, 80 m/s^2), so a value past a
    // limit is measured and not clipped.
    static constexpr std::array<std::array<std::uint8_t, 2U>, 5U> kSetup{{
        {0x00U, 0x00U}, {0x01U, 0x1FU}, {0x10U, 0x00U}, {0x11U, 0x00U}, {0x14U, 0x1FU}}};
    static constexpr float kRadPerCount = 0.017453292F / 16.4F;
    static constexpr float kMps2PerCount = 9.80665F / 2048.0F;
    // A live sensor always has noise in its lowest bits. Samples arrive every
    // 0.9 ms, so equal readings count only once 2 ms have passed.
    static constexpr std::uint32_t kFrozenReads = 25U;
    static constexpr std::uint64_t kFreshUs = 2'000U;

    void restart() noexcept {
        select_bank(0U);
        write(0x06U, 0x80U);  // device reset
        enter(ImuState::starting, clock_.now_us());
    }

    void wake(const std::uint64_t now) noexcept {
        select_bank(0U);
        who_am_i_ = read(0x00U);
        if (who_am_i_ != kWhoAmI) {
            enter(ImuState::absent, now);
            return;
        }
        write(0x03U, 0x10U);  // SPI only
        write(0x06U, 0x01U);  // awake, best clock
        write(0x07U, 0x00U);  // all axes on
        enter(ImuState::waking, now);
    }

    void configure(const std::uint64_t now) noexcept {
        bool matches = true;
        select_bank(2U);
        for (const auto& item : kSetup) {
            write(item[0], item[1]);
        }
        for (const auto& item : kSetup) {
            matches = read(item[0]) == item[1] && matches;
        }
        select_bank(0U);
        matches = read(0x06U) == 0x01U && matches;
        repeats_ = 0U;
        changed_at_ = now;
        enter(matches ? ImuState::running : ImuState::misconfigured, now);
    }

    void measure(const std::uint64_t now) noexcept {
        std::array<std::uint8_t, 14U> raw{};
        select();
        (void)transfer(0x80U | 0x2DU);
        std::generate(raw.begin(), raw.end(), [this] { return transfer(0U); });
        deselect();
        if (raw != previous_) {
            previous_ = raw;
            repeats_ = 0U;
            changed_at_ = now;
        } else if (now - changed_at_ >= kFreshUs && ++repeats_ >= kFrozenReads) {
            enter(ImuState::frozen, now);
            return;
        }
        for (std::size_t axis = 0U; axis < 3U; ++axis) {
            latest_.acceleration_mps2[axis] = word(raw, 2U * axis) * kMps2PerCount;
            latest_.angular_velocity_rad_s[axis] = word(raw, 6U + 2U * axis) * kRadPerCount;
        }
        latest_.temperature_c = word(raw, 12U) / 333.87F + 21.0F;
        latest_.captured_at_us = now;
        latest_.valid = !timed_out_;
        if (timed_out_) {
            enter(ImuState::frozen, now);
        }
    }

    [[nodiscard]] static float word(const std::array<std::uint8_t, 14U>& raw,
                                    const std::size_t at) noexcept {
        const auto bits = static_cast<std::uint16_t>((raw[at] << 8U) | raw[at + 1U]);
        return static_cast<float>(static_cast<std::int16_t>(bits));
    }

    void enter(const ImuState state, const std::uint64_t now) noexcept {
        state_ = state;
        since_ = now;
        timed_out_ = false;
    }

    void select() noexcept { bus_.write(reg::kGpioB + reg::kBrr, 1U << 12U); }
    void deselect() noexcept { bus_.write(reg::kGpioB + reg::kBsrr, 1U << 12U); }
    void select_bank(const std::uint8_t bank) noexcept {
        write(kBankSelect, static_cast<std::uint8_t>(bank << 4U));
    }

    void write(const std::uint8_t address, const std::uint8_t value) noexcept {
        select();
        (void)transfer(address);
        (void)transfer(value);
        deselect();
    }

    [[nodiscard]] std::uint8_t read(const std::uint8_t address) noexcept {
        select();
        (void)transfer(static_cast<std::uint8_t>(0x80U | address));
        const auto value = transfer(0U);
        deselect();
        return value;
    }

    [[nodiscard]] std::uint8_t transfer(const std::uint8_t out) noexcept {
        bus_.write(reg::kSpi2 + reg::kSpiDr, out);
        for (std::uint32_t i = 0U; i < 1'000U; ++i) {
            if ((bus_.read(reg::kSpi2 + reg::kSpiSr) & 1U) != 0U) {
                return static_cast<std::uint8_t>(bus_.read(reg::kSpi2 + reg::kSpiDr));
            }
        }
        timed_out_ = true;
        return 0xFFU;
    }

    Bus& bus_;
    const hal::MonotonicClock& clock_;
    std::uint32_t apb1_clock_hz_;
    ImuState state_{ImuState::absent};
    std::uint64_t since_{0U};
    std::uint64_t changed_at_{0U};
    std::uint32_t repeats_{0U};
    std::uint8_t who_am_i_{0U};
    bool timed_out_{false};
    std::array<std::uint8_t, 14U> previous_{};
    hal::ImuSample latest_{};
};

}  // namespace r2::drivers
