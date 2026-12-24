// Drive bench image (Snapper): wheels-up motor and steering discovery.
//
// It answers which bridge input is forward, which connector steers, and which
// way each encoder counts. It is not the driving firmware: it never runs the
// control loop and cannot hold an actuator on for more than one second.

#include "peer.hpp"
#include "pulse_control.hpp"

#include "../encoder/handshake.hpp"  // key page, boot journal, image digest, UART

#include "r2/drivers/battery.hpp"
#include "r2/drivers/encoders.hpp"
#include "r2/drivers/imu_icm20948.hpp"
#include "r2/drivers/motor_bridge.hpp"
#include "r2/drivers/servo.hpp"
#include "r2/drivers/stop_key.hpp"

#include <cstdint>

namespace {

constexpr std::uint32_t kClockHz = 8'000'000U;  // HSI, not the PLL
constexpr std::uint32_t kReportMs = 50U;
constexpr std::uint32_t kSensorMs = 5U;

r2::drivers::Mmio g_bus;
volatile std::uint32_t g_milliseconds;

struct TickClock final : r2::hal::MonotonicClock {
    [[nodiscard]] std::uint64_t now_us() const noexcept override {
        return static_cast<std::uint64_t>(g_milliseconds) * 1'000U;
    }
};

using Servo = r2::drivers::ServoStm32<r2::drivers::Mmio>;
using Control = drive_bench::PulseControl<Servo>;

struct Actions {
    Control& control;
    [[nodiscard]] drive_bench::Result start(const drive_bench::Pulse& pulse) noexcept {
        __asm volatile("cpsid i" ::: "memory");
        const auto result = control.start(pulse);
        __asm volatile("cpsie i" ::: "memory");
        return result;
    }
    void stop() noexcept {
        __asm volatile("cpsid i" ::: "memory");
        control.stop();
        __asm volatile("cpsie i" ::: "memory");
    }
};

Servo* g_servo;
Control* g_control;
r2::drivers::StopKeyStm32<r2::drivers::Mmio> g_stop_key{g_bus};

void start_tick() {
    g_bus.write(0xE000'E014U, kClockHz / 1'000U - 1U);
    g_bus.write(0xE000'E018U, 0U);
    g_bus.write(0xE000'E010U, 7U);
}

// About 250 ms. It resets the board, which releases every bridge input.
bool start_watchdog() {
    g_bus.write(r2::drivers::reg::kIwdg, 0xCCCCU);
    g_bus.write(r2::drivers::reg::kIwdg, 0x5555U);
    g_bus.write(r2::drivers::reg::kIwdg + 4U, 3U);     // LSI / 32
    g_bus.write(r2::drivers::reg::kIwdg + 8U, 312U);
    for (std::uint32_t i = 0U; i < 100'000U; ++i) {
        if (g_bus.read(r2::drivers::reg::kIwdg + 12U) == 0U) {
            g_bus.write(r2::drivers::reg::kIwdg, 0xAAAAU);
            return true;
        }
    }
    return false;
}

[[noreturn]] void halt() {
    for (;;) {
    }
}

}  // namespace

extern "C" void SysTick_Handler() {
    g_milliseconds = g_milliseconds + 1U;
    g_stop_key.on_millisecond();
    if (g_control != nullptr) {
        if (g_stop_key.asserted()) {
            g_control->lock();
        }
        g_control->on_millisecond();
    }
}

extern "C" void TIM7_IRQHandler() { g_servo->on_timer_interrupt(); }

extern "C" int r2_app_main() {
    // Bridge inputs go low before anything else can fail.
    static r2::drivers::MotorBridgeStm32<r2::drivers::Mmio> motors{
        g_bus, kClockHz, static_cast<std::int16_t>(drive_bench::kMaximumMotorPermille * 32'767 / 1'000)};
    motors.initialize();

    uart_bench::Mmio uart;
    if (!uart_bench::init(uart)) {
        halt();
    }
    static drive_bench::Identity identity;
    identity.version = (LAB_VERSION_MAJOR << 16U) | (LAB_VERSION_MINOR << 8U) | LAB_VERSION_PATCH;
    if (handshake::read_device_key(identity.device_key)) {
        identity.image_digest = handshake::firmware_digest();
        identity.boot = handshake::reserve_boot(uart);  // 0 disables the peer
    }

    static Servo servo{g_bus, kClockHz,
                       {static_cast<std::uint16_t>(drive_bench::kMinimumServoUs),
                        static_cast<std::uint16_t>(drive_bench::kMaximumServoUs)}};
    g_servo = &servo;
    servo.initialize();
    g_stop_key.initialize();
    static Control control{motors, servo};
    g_control = &control;

    static const TickClock clock;
    static r2::drivers::EncoderBankStm32<r2::drivers::Mmio> encoders{g_bus, clock};
    encoders.initialize();
    static r2::drivers::BatteryMonitorStm32<r2::drivers::Mmio> battery{g_bus, clock, kClockHz};
    (void)battery.initialize();  // a failure is reported as an invalid reading
    static r2::drivers::ImuIcm20948<r2::drivers::Mmio> imu{g_bus, clock, kClockHz};
    imu.initialize();

    static Actions actions{control};
    static drive_bench::Peer<Actions> peer{identity, actions};
    start_tick();
    uart_irq::enable(uart);
    if (!start_watchdog()) {
        halt();
    }

    std::uint32_t reported = 0U;
    std::uint32_t sensed = 0U;
    drive_bench::Telemetry telemetry;
    for (;;) {
        g_bus.write(r2::drivers::reg::kIwdg, 0xAAAAU);
        const std::uint32_t now = g_milliseconds;
        if (now - sensed >= kSensorMs) {
            sensed = now;
            telemetry.battery = battery.sample();
            telemetry.imu = imu.sample();
            telemetry.imu_state = static_cast<std::uint8_t>(imu.state());
            telemetry.imu_who_am_i = imu.who_am_i();
        }
        if (peer.transmitting()) {
            if (uart_bench::try_write(uart, peer.next_byte())) {
                peer.byte_sent();
            }
            continue;
        }
        std::uint16_t entry = 0U;
        if (uart_irq::pop(entry)) {
            peer.receive(static_cast<std::uint8_t>(entry), (entry & uart_irq::gap_before) != 0U);
            continue;
        }
        if (now - reported >= kReportMs) {
            reported = now;
            const auto wheels = encoders.snapshot();
            telemetry.left = wheels.left_count;
            telemetry.right = wheels.right_count;
            telemetry.stop_key = g_stop_key.asserted();
            telemetry.active = control.active();
            telemetry.remaining_ms = control.remaining_ms();
            peer.report(telemetry);
        }
    }
}
