#pragma once

// The board's private flash pages. In the format the bench images and the flash
// kit use: a key record at 0x0803F000 and a journal of used boot numbers at
// 0x0803F800, one half-word per boot. The linker script keeps both free.
//
// The calibration is two copies of a ConfigurationStore record, at 0x0803A000 and
// 0x0803A800, far above the image.

#include "r2/drivers/stm32f103_registers.hpp"
#include "r2/hal/interfaces.hpp"
#include "r2/protocol/mac.hpp"

#include <algorithm>
#include <array>
#include <cstddef>
#include <cstdint>
#include <cstring>

namespace r2::drivers {

inline constexpr std::uintptr_t kKeyRecord = 0x0803'F000U;
inline constexpr std::uintptr_t kBootJournal = 0x0803'F800U;
inline constexpr std::uint32_t kBootSlots = 1'024U;
inline constexpr std::uint32_t kCalibrationA = 0x0803'A000U;
inline constexpr std::uint32_t kCalibrationB = 0x0803'A800U;

// Flash as the firmware sees it: readable only. The calibration is written with
// the flashing tool, so nothing on the serial link can change it.
template <class Bus>
class ReadOnlyFlash final : public hal::PersistentStorage {
public:
    explicit ReadOnlyFlash(Bus& bus) noexcept : bus_(bus) {}

    [[nodiscard]] std::size_t erase_block_size() const noexcept override { return 2'048U; }
    [[nodiscard]] bool read(const std::uint32_t address, std::uint8_t* destination,
                            const std::size_t length) const noexcept override {
        if (address % 4U != 0U || length % 4U != 0U) {
            return false;
        }
        for (std::size_t i = 0U; i < length; i += 4U) {
            const std::uint32_t word = bus_.read(address + i);
            std::memcpy(destination + i, &word, 4U);
        }
        return true;
    }
    [[nodiscard]] bool erase(std::uint32_t, std::size_t) noexcept override { return false; }
    [[nodiscard]] bool write(std::uint32_t, const std::uint8_t*, std::size_t) noexcept override {
        return false;
    }

private:
    Bus& bus_;
};

// False for a missing, damaged or blank key.
template <class Bus>
[[nodiscard]] bool read_device_key(Bus& bus, std::array<std::uint8_t, 32U>& key) noexcept {
    std::array<std::uint8_t, 72U> record{};
    for (std::size_t i = 0U; i < record.size(); i += 4U) {
        const std::uint32_t word = bus.read(kKeyRecord + i);
        std::memcpy(&record[i], &word, 4U);
    }
    namespace crypto = r2::protocol::internal;
    crypto::Sha256Ctx context{};
    crypto::sha256_init(context);
    crypto::sha256_update(context, record.data(), 40U);
    const auto digest = crypto::sha256_finalize(context);
    const auto all = [&record](const std::uint8_t value) {
        return std::all_of(record.begin() + 8, record.begin() + 40,
                           [value](const std::uint8_t byte) { return byte == value; });
    };
    if (std::memcmp(record.data(), "KR2KEY01", 8U) != 0 ||
        !std::equal(digest.begin(), digest.end(), record.begin() + 40) || all(0U) || all(0xFFU)) {
        return false;
    }
    std::copy_n(record.begin() + 8, key.size(), key.begin());
    return true;
}

// Use up the next boot number and return it. 0 if the journal is full or
// inconsistent, or the write cannot be confirmed. Call on the reset clock.
template <class Bus>
[[nodiscard]] std::uint32_t reserve_boot(Bus& bus) noexcept {
    const auto slot = [&bus](const std::uint32_t index) {
        const std::uint32_t word = bus.read(kBootJournal + 4U * (index / 2U));
        return static_cast<std::uint16_t>(word >> (16U * (index % 2U)));
    };
    std::uint32_t used = 0U;
    while (used < kBootSlots && slot(used) == 0U) {
        ++used;
    }
    for (std::uint32_t i = used; i < kBootSlots; ++i) {
        if (slot(i) != 0xFFFFU) {
            return 0U;
        }
    }
    constexpr std::uintptr_t kStatus = reg::kFlash + reg::kFlashSr;
    constexpr std::uintptr_t kControl = reg::kFlash + reg::kFlashCr;
    constexpr std::uint32_t kLocked = 0x80U;
    if (used == kBootSlots || (bus.read(kStatus) & 1U) != 0U) {
        return 0U;
    }
    if ((bus.read(kControl) & kLocked) != 0U) {
        bus.write(reg::kFlash + reg::kFlashKeyr, 0x4567'0123U);
        bus.write(reg::kFlash + reg::kFlashKeyr, 0xCDEF'89ABU);
    }
    if (bus.read(kControl) != 0U) {
        return 0U;
    }
    bus.write(kStatus, 0x34U);  // clear old results
    bus.write(kControl, 1U);    // program
    bus.write16(kBootJournal + 2U * used, 0U);
    std::uint32_t status = bus.read(kStatus);
    for (std::uint32_t i = 0U; i < 100'000U && (status & 1U) != 0U; ++i) {
        status = bus.read(kStatus);
    }
    bus.write(kControl, 0U);
    bus.write(kControl, kLocked);
    const bool written = (status & 0x35U) == 0x20U && slot(used) == 0U &&
                         (bus.read(kControl) & kLocked) != 0U;
    return written ? used + 1U : 0U;
}

}  // namespace r2::drivers
