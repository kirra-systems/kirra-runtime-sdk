#pragma once

// Snapper's hardware seams for the Application (YB-ERF01-V3.0 board).
//
// Real: clock, watchdog, supply, wheel encoders, IMU, battery and stop key.
// Locked: motors and steering. No code path here can hand a motor or servo pin
// to a timer, whatever the control loop asks for.
// The serial link is separate, in link.hpp.

#include "r2/application/control_loop.hpp"
#include "r2/application/safe_hal.hpp"
#include "r2/drivers/battery.hpp"
#include "r2/drivers/buzzer.hpp"
#include "r2/drivers/encoders.hpp"
#include "r2/drivers/imu_icm20948.hpp"
#include "r2/drivers/motor_bridge.hpp"
#include "r2/drivers/stm32f103_registers.hpp"
#include "r2/drivers/stop_key.hpp"
#include "r2/drivers/supply_monitor.hpp"
#include "r2/drivers/tick_clock.hpp"
#include "r2/drivers/watchdog.hpp"
#include "r2/hal/board_manifest.hpp"

#include <cstdint>

namespace snapper {

// Unlocking takes the wheels-up results in kSnapperHarness and real actuators in
// Hal::bundle(). Changing the flag alone must not build.
static_assert(!r2::hal::kSnapperHarness.actuation_enabled,
              "wire the bench-verified motor and steering drivers before enabling actuation");

// From the stock firmware on an emulated MCU, to be confirmed by the wheels-up
// test: forward is input B on M1 and input A on M4, the PWM starts at 44.4 %, and
// both inputs are high at standstill.
inline constexpr r2::drivers::MotorCalibration kMotorCandidate{true, false, 14'563, true};

template <class Bus>
class Hal {
public:
    // clock_hz drives the core, APB2 and the timers; apb1_hz the IMU's SPI port.
    Hal(Bus& bus, const std::uint32_t clock_hz, const std::uint32_t apb1_hz) noexcept
        : clock_hz_(clock_hz),
          clock_(bus),
          watchdog_(bus),
          bridge_(bus, clock_hz, 0, kMotorCandidate),
          encoders_(bus, clock_, clock_hz),
          imu_(bus, clock_, apb1_hz),
          battery_(bus, clock_, clock_hz),
          stop_key_(bus),
          supply_(bus),
          buzzer_(bus),
          bus_(bus) {}

    // Hold the inputs of all four motor outputs low. Call first after reset.
    void hold_motors_off() noexcept {
        bridge_.initialize();
        namespace reg = r2::drivers::reg;
        // This R2 has nothing on M2 (PC8, PC9) and M3 (PA8, PA11).
        r2::drivers::modify(bus_, reg::kApb2Enable, 0U, 0x0014U);  // GPIOA, GPIOC
        (void)bus_.read(reg::kApb2Enable);
        bus_.write(reg::kGpioC + reg::kBrr, 0x0300U);
        bus_.write(reg::kGpioA + reg::kBrr, 0x0900U);
        r2::drivers::modify(bus_, reg::kGpioC + reg::kCrh, 0x0000'00FFU, 0x0000'0022U);
        r2::drivers::modify(bus_, reg::kGpioA + reg::kCrh, 0x0000'F00FU, 0x0000'2002U);
        buzzer_.initialize();
    }

    // False if the watchdog did not start; a sensor that fails here reads as
    // invalid instead.
    [[nodiscard]] bool initialize() noexcept {
        hold_motors_off();
        supply_.initialize();
        encoders_.initialize();
        (void)battery_.initialize();
        imu_.initialize();
        stop_key_.initialize();
        clock_.start(clock_hz_);
        return watchdog_.start();
    }

    // Call from SysTick_Handler.
    void on_millisecond() noexcept {
        clock_.on_millisecond();
        stop_key_.on_millisecond();
    }

    // Only for a valid, calibrated configuration.
    void set_battery_divider(const float ratio) noexcept { battery_.set_divider_ratio(ratio); }

    // Call once per control cycle, after it.
    void sound_alerts(const r2::application::Application& app) noexcept {
        using r2::safety::Fault;
        // A board without calibration is not news, and a stopped command stream is
        // how the host normally ends a drive.
        const std::uint64_t quiet = r2::safety::bit(Fault::configuration_invalid) |
                                    r2::safety::bit(Fault::command_timeout);
        const std::uint64_t faults = app.active_faults() | app.latched_faults();
        buzzer_.write(alerts_.update(
            faults & ~quiet,
            (faults & r2::safety::bit(Fault::battery_undervoltage)) != 0U));
    }

    // Call every few milliseconds before the first control cycle, until true.
    // The IMU needs about 150 ms to start, which the safety manager would
    // otherwise latch as a fault. After the time limit the loop starts anyway
    // and a missing sensor becomes that fault.
    [[nodiscard]] bool settled() noexcept {
        watchdog_.service();
        const bool imu = imu_.sample().valid;
        const bool battery = battery_.sample().voltage_valid;
        return (imu && battery) || clock_.now_us() >= kSettleLimitUs;
    }

    [[nodiscard]] const r2::hal::MonotonicClock& clock() const noexcept { return clock_; }

    [[nodiscard]] r2::application::HalBundle bundle(r2::hal::Transport& link) noexcept {
        return {clock_,   locked_motors_, locked_steering_, encoders_, imu_,
                battery_, stop_key_,      watchdog_,        link,      supply_};
    }

private:
    static constexpr std::uint64_t kSettleLimitUs = 500'000U;

    std::uint32_t clock_hz_;
    r2::drivers::TickClockStm32<Bus> clock_;
    r2::drivers::WatchdogStm32<Bus> watchdog_;
    r2::drivers::MotorBridgeStm32<Bus> bridge_;  // used only to hold its pins low
    r2::drivers::EncoderBankStm32<Bus> encoders_;
    r2::drivers::ImuIcm20948<Bus> imu_;
    r2::drivers::BatteryMonitorStm32<Bus> battery_;
    r2::drivers::StopKeyStm32<Bus> stop_key_;
    r2::drivers::SupplyMonitorStm32<Bus> supply_;
    r2::drivers::BuzzerStm32<Bus> buzzer_;
    r2::drivers::Alerts alerts_;
    Bus& bus_;
    r2::application::SafeMotorBridge locked_motors_;
    r2::application::SafeSteeringActuator locked_steering_;
};

}  // namespace snapper
