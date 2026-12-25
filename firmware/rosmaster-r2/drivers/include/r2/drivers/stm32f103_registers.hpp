#pragma once

// Register addresses used by the STM32F103RCT6 drivers (RM0008).
//
// Every driver is a template over a Bus with read(address) and
// write(address, value). The target passes Mmio; host tests pass a recording
// fake, so register sequences are checked without a board.

#include <cstdint>

namespace r2::drivers {

struct Mmio {
    [[nodiscard]] std::uint32_t read(const std::uintptr_t address) const noexcept {
        return *reinterpret_cast<const volatile std::uint32_t*>(address);
    }
    void write(const std::uintptr_t address, const std::uint32_t value) const noexcept {
        *reinterpret_cast<volatile std::uint32_t*>(address) = value;
    }
    // Flash is programmed in half-words.
    void write16(const std::uintptr_t address, const std::uint16_t value) const noexcept {
        *reinterpret_cast<volatile std::uint16_t*>(address) = value;
    }
};

namespace reg {
inline constexpr std::uintptr_t kRccControl = 0x4002'1000U;
inline constexpr std::uintptr_t kRccConfig = 0x4002'1004U;
inline constexpr std::uintptr_t kApb2Enable = 0x4002'1018U;
inline constexpr std::uintptr_t kApb1Enable = 0x4002'101CU;
inline constexpr std::uintptr_t kRccStatus = 0x4002'1024U;
inline constexpr std::uintptr_t kPowerControl = 0x4000'7000U;
inline constexpr std::uintptr_t kPowerStatus = 0x4000'7004U;
inline constexpr std::uintptr_t kExti = 0x4001'0400U;
inline constexpr std::uintptr_t kAfioMapr = 0x4001'0004U;
inline constexpr std::uintptr_t kGpioA = 0x4001'0800U;
inline constexpr std::uintptr_t kGpioB = 0x4001'0C00U;
inline constexpr std::uintptr_t kGpioC = 0x4001'1000U;
inline constexpr std::uintptr_t kGpioD = 0x4001'1400U;
inline constexpr std::uintptr_t kTim1 = 0x4001'2C00U;
inline constexpr std::uintptr_t kTim2 = 0x4000'0000U;
inline constexpr std::uintptr_t kTim3 = 0x4000'0400U;
inline constexpr std::uintptr_t kTim7 = 0x4000'1400U;
inline constexpr std::uintptr_t kTim8 = 0x4001'3400U;
inline constexpr std::uintptr_t kAdc1 = 0x4001'2400U;
inline constexpr std::uintptr_t kSpi2 = 0x4000'3800U;
inline constexpr std::uintptr_t kIwdg = 0x4000'3000U;
inline constexpr std::uintptr_t kUsart1 = 0x4001'3800U;
inline constexpr std::uintptr_t kFlash = 0x4002'2000U;
inline constexpr std::uintptr_t kNvicEnable1 = 0xE000'E104U;
inline constexpr std::uintptr_t kSysTickControl = 0xE000'E010U;
inline constexpr std::uintptr_t kSysTickLoad = 0xE000'E014U;
inline constexpr std::uintptr_t kSysTickValue = 0xE000'E018U;

// GPIO offsets.
inline constexpr std::uintptr_t kCrl = 0x00U;
inline constexpr std::uintptr_t kCrh = 0x04U;
inline constexpr std::uintptr_t kIdr = 0x08U;
inline constexpr std::uintptr_t kBsrr = 0x10U;
inline constexpr std::uintptr_t kBrr = 0x14U;

// Timer offsets.
inline constexpr std::uintptr_t kCr1 = 0x00U;
inline constexpr std::uintptr_t kSmcr = 0x08U;
inline constexpr std::uintptr_t kDier = 0x0CU;
inline constexpr std::uintptr_t kSr = 0x10U;
inline constexpr std::uintptr_t kEgr = 0x14U;
inline constexpr std::uintptr_t kCcmr1 = 0x18U;
inline constexpr std::uintptr_t kCcmr2 = 0x1CU;
inline constexpr std::uintptr_t kCcer = 0x20U;
inline constexpr std::uintptr_t kCnt = 0x24U;
inline constexpr std::uintptr_t kPsc = 0x28U;
inline constexpr std::uintptr_t kArr = 0x2CU;
inline constexpr std::uintptr_t kCcr1 = 0x34U;
inline constexpr std::uintptr_t kCcr2 = 0x38U;
inline constexpr std::uintptr_t kCcr3 = 0x3CU;
inline constexpr std::uintptr_t kBdtr = 0x44U;

// ADC offsets.
inline constexpr std::uintptr_t kAdcSr = 0x00U;
inline constexpr std::uintptr_t kAdcCr1 = 0x04U;
inline constexpr std::uintptr_t kAdcCr2 = 0x08U;
inline constexpr std::uintptr_t kAdcSmpr1 = 0x0CU;
inline constexpr std::uintptr_t kAdcSqr1 = 0x2CU;
inline constexpr std::uintptr_t kAdcSqr3 = 0x34U;
inline constexpr std::uintptr_t kAdcDr = 0x4CU;

// Independent watchdog offsets.
inline constexpr std::uintptr_t kIwdgPrescaler = 0x04U;
inline constexpr std::uintptr_t kIwdgReload = 0x08U;
inline constexpr std::uintptr_t kIwdgStatus = 0x0CU;

// External interrupt offsets.
inline constexpr std::uintptr_t kExtiImr = 0x00U;
inline constexpr std::uintptr_t kExtiRtsr = 0x08U;
inline constexpr std::uintptr_t kExtiPr = 0x14U;

// USART offsets.
inline constexpr std::uintptr_t kUsartSr = 0x00U;
inline constexpr std::uintptr_t kUsartDr = 0x04U;
inline constexpr std::uintptr_t kUsartBrr = 0x08U;
inline constexpr std::uintptr_t kUsartCr1 = 0x0CU;
inline constexpr std::uintptr_t kUsartCr2 = 0x10U;
inline constexpr std::uintptr_t kUsartCr3 = 0x14U;

// Flash controller offsets.
inline constexpr std::uintptr_t kFlashAcr = 0x00U;
inline constexpr std::uintptr_t kFlashKeyr = 0x04U;
inline constexpr std::uintptr_t kFlashSr = 0x0CU;
inline constexpr std::uintptr_t kFlashCr = 0x10U;

// SPI offsets.
inline constexpr std::uintptr_t kSpiCr1 = 0x00U;
inline constexpr std::uintptr_t kSpiCr2 = 0x04U;
inline constexpr std::uintptr_t kSpiSr = 0x08U;
inline constexpr std::uintptr_t kSpiDr = 0x0CU;
}  // namespace reg

template <class Bus>
void modify(Bus& bus, const std::uintptr_t address, const std::uint32_t clear,
            const std::uint32_t set) noexcept {
    bus.write(address, (bus.read(address) & ~clear) | set);
}

// SWJ_CFG reads back undefined, so every MAPR write restates it: SWD on, JTAG
// off (PB3/PA15 are the M1 encoder).
template <class Bus>
void remap(Bus& bus, const std::uint32_t clear, const std::uint32_t set) noexcept {
    modify(bus, reg::kAfioMapr, clear | 0x0700'0000U, set | 0x0200'0000U);
}

}  // namespace r2::drivers
