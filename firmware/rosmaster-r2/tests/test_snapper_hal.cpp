// Snapper's hardware seams under the real Application: each sensor must reach the
// safety manager, and no command may reach a motor or servo pin.

#include "host_hal.hpp"
#include "snapper_hal.hpp"

#include "r2/application/runner.hpp"

#include <array>
#include <cstdint>
#include <cstdio>
#include <map>
#include <optional>

namespace {

namespace reg = r2::drivers::reg;
using r2::safety::Fault;
using r2::safety::SafetyState;

int failures = 0;
void check(const bool ok, const char* what) {
    if (!ok) {
        ++failures;
        std::fprintf(stderr, "FAIL: %s\n", what);
    }
}

// The board's registers, with an ICM-20948 on SPI2 and a finished ADC.
struct Board {
    std::map<std::uintptr_t, std::uint32_t> words;
    std::map<unsigned, std::uint8_t> chip;  // bank << 8 | register
    unsigned bank{0U};
    bool first{true};
    std::uint8_t command{0U};
    std::uint8_t reply{0U};
    std::uint32_t battery_raw{3'700U};  // 12.0 V
    bool key_down{false};
    bool actuated{false};  // a motor or servo pin was ever driven

    Board() {
        chip[0U] = 0xEAU;
        chip[0x31U] = 0x08U;  // 1 g on z
        words[reg::kGpioB] = words[reg::kGpioC] = 0x4444'4444U;
    }
    std::uint32_t read(const std::uintptr_t a) {
        if (a == reg::kSpi2 + reg::kSpiSr) {
            return 3U;
        }
        if (a == reg::kSpi2 + reg::kSpiDr) {
            return reply;
        }
        if (a == reg::kAdc1 + reg::kAdcSr) {
            return 2U;
        }
        if (a == reg::kAdc1 + reg::kAdcDr) {
            return battery_raw;
        }
        if (a == reg::kAdc1 + reg::kAdcCr2) {
            return words[a] & ~0x0CU;
        }
        if (a == reg::kGpioD + reg::kIdr) {
            return key_down ? 0U : 4U;
        }
        return words[a];
    }
    void write(const std::uintptr_t a, const std::uint32_t v) {
        words[a] = v;
        if (a == reg::kSpi2 + reg::kSpiDr) {
            spi(v);
        } else if (a == reg::kGpioB + reg::kBsrr && v == 0x1000U) {
            first = true;
        }
        // Timer outputs on, a motor pin on a timer or high, or a servo pin (PC0
        // to PC3) as an output.
        if (((a == reg::kTim1 + reg::kBdtr || a == reg::kTim8 + reg::kBdtr) && v != 0U) ||
            (a == reg::kGpioC && ((v >> 24U) == 0xAAU || (v & 0x3333U) != 0U)) ||
            (a == reg::kGpioB && (v & 0xFFU) == 0xAAU) ||
            (a == reg::kGpioC + reg::kBsrr && (v & 0xCFU) != 0U) ||
            (a == reg::kGpioB + reg::kBsrr && (v & 0x3U) != 0U)) {
            actuated = true;
        }
    }

private:
    void spi(const std::uint32_t v) {
        if (first) {
            command = static_cast<std::uint8_t>(v);
            first = false;
            return;
        }
        const unsigned address = command & 0x7FU;
        const unsigned key = bank << 8U | address;
        if ((command & 0x80U) != 0U) {
            reply = chip[key];
            if (key == 0x2EU) {
                ++chip[key];  // sensor noise
            }
        } else if (address == 0x7FU) {
            bank = v >> 4U;
        } else {
            chip[key] = static_cast<std::uint8_t>(v);
        }
        command = static_cast<std::uint8_t>(command + 1U);
    }
};

struct Rig {
    Board board;
    snapper::Hal<Board> hal{board, 8'000'000U};
    app_test::TestTransport link;
    std::array<std::uint8_t, r2::protocol::kMacKeySize> key{{1U}};
    std::optional<r2::application::Application> app;
    r2::application::RunnerState runner;
    std::uint32_t sequence{0U};

    void run_ms(const int milliseconds) {
        for (int i = 0; i < milliseconds; ++i) {
            hal.on_millisecond();
        }
    }
    // Returns the settling time in milliseconds.
    int boot(const bool calibrated) {
        check(hal.initialize(), "the watchdog starts");
        int waited = 0;
        while (!hal.settled()) {
            run_ms(5);
            waited += 5;
        }
        const auto seams = hal.bundle();
        // The image's link is silent. A test link stands in for it, to show that
        // an authenticated command still moves nothing.
        app.emplace(r2::application::HalBundle{seams.clock, seams.motors, seams.steering,
                                               seams.encoders, seams.imu, seams.battery,
                                               seams.emergency_stop, seams.watchdog, link},
                    app_test::make_config(calibrated ? app_test::calibrated_platform()
                                                     : r2::application::factory_defaults(),
                                          key));
        app->initialize();
        return waited;
    }
    void cycle(const int count = 1) {
        for (int i = 0; i < count; ++i) {
            run_ms(10);
            r2::application::run_cycle(*app, hal.clock(), runner, 0.01);
        }
    }
    void send(const r2::protocol::EncodedFrame& frame) {
        link.clear();
        link.push(frame);
        cycle();
        link.clear();
    }
    void drive() {
        // Activating without a fresh command is a command timeout.
        send(app_test::make_motion_frame(key, ++sequence, 0.5F, 0.5F, 1U, true));
        send(app_test::make_control_frame(key, r2::protocol::MessageType::arm, ++sequence));
        send(app_test::make_control_frame(key, r2::protocol::MessageType::activate, ++sequence));
        send(app_test::make_motion_frame(key, ++sequence, 0.5F, 0.5F, 1U, true));
    }
    [[nodiscard]] bool active(const Fault fault) const {
        return (app->active_faults() & r2::safety::bit(fault)) != 0U;
    }
    [[nodiscard]] bool latched(const Fault fault) const {
        return (app->latched_faults() & r2::safety::bit(fault)) != 0U;
    }
};

void test_image_configuration_refuses_to_arm() {
    Rig rig;
    const int waited = rig.boot(false);
    check(waited >= 150 && waited < 250, "the loop waits for the IMU to start");
    rig.cycle(100);
    check(rig.app->active_faults() == r2::safety::bit(Fault::configuration_invalid),
          "healthy sensors raise no fault of their own");
    rig.drive();
    check(rig.app->safety_state() == SafetyState::fault_latched, "an uncalibrated board cannot arm");
    check(!rig.board.actuated, "nothing was driven");
}

void test_locked_even_when_active() {
    Rig rig;
    (void)rig.boot(true);
    rig.cycle(100);
    check(rig.app->safety_state() == SafetyState::standby && rig.app->active_faults() == 0U,
          "healthy sensors pass every safety check");
    rig.drive();
    check(rig.app->safety_state() == SafetyState::active, "a calibrated loop would drive");
    check(rig.app->last_left_duty_q15() != 0 && rig.app->last_steering_pulse_us() != 1'500U,
          "and asked for output");
    check(!rig.board.actuated, "but no motor or servo pin moved");
}

void test_sensors_reach_the_safety_manager() {
    {
        Rig rig;
        (void)rig.boot(true);
        rig.board.battery_raw = 2'900U;  // 9.4 V
        rig.cycle(3);
        check(rig.active(Fault::battery_undervoltage), "a low battery is a fault");
    }
    {
        Rig rig;
        (void)rig.boot(true);
        rig.cycle();
        rig.board.chip[0x2DU] = 0x7FU;  // 16 g on x
        rig.cycle(2);
        check(rig.active(Fault::imu_invalid), "an impossible acceleration is a fault");
    }
    {
        Rig rig;
        rig.board.chip[0U] = 0U;
        check(rig.boot(true) == 500, "a missing IMU does not block the start");
        rig.cycle(60);
        check(rig.latched(Fault::imu_invalid), "and becomes a latched fault");
    }
    {
        Rig rig;
        (void)rig.boot(true);
        rig.cycle();
        rig.board.words[reg::kTim2 + reg::kCnt] = 1'000U;  // one turn in 10 ms
        rig.cycle();
        check(rig.latched(Fault::encoder_implausible) && rig.latched(Fault::motor_runaway),
              "an impossible wheel speed is a fault");
    }
    {
        Rig rig;
        (void)rig.boot(true);
        rig.board.key_down = true;
        rig.cycle();
        rig.board.key_down = false;
        rig.cycle();
        check(rig.latched(Fault::emergency_stop) && rig.active(Fault::emergency_stop),
              "the stop key holds after release");
    }
}

void test_loop_feeds_the_watchdog_and_checks_its_pace() {
    Rig rig;
    (void)rig.boot(true);
    rig.cycle();
    rig.board.words[reg::kIwdg] = 0U;
    rig.cycle();
    check(rig.board.words[reg::kIwdg] == 0xAAAAU, "each cycle services the watchdog");
    rig.run_ms(30);
    rig.cycle();
    check(rig.latched(Fault::control_deadline_missed), "a late cycle is a fault");

    Board stuck;
    stuck.words[reg::kIwdg + reg::kIwdgStatus] = 1U;
    snapper::Hal<Board> hal{stuck, 8'000'000U};
    check(!hal.initialize() && !stuck.actuated, "no watchdog, no start");
}

void test_clock_does_not_wrap() {
    Board board;
    r2::drivers::TickClockStm32<Board> clock{board, 0xFFFF'FFFFU};
    const auto before = clock.now_us();
    clock.on_millisecond();
    check(clock.now_us() == before + 1'000U, "time continues past 32 bits");
}

}  // namespace

int main() {
    test_image_configuration_refuses_to_arm();
    test_locked_even_when_active();
    test_sensors_reach_the_safety_manager();
    test_loop_feeds_the_watchdog_and_checks_its_pace();
    test_clock_does_not_wrap();
    if (failures == 0) {
        std::puts("snapper HAL tests passed");
    }
    return failures == 0 ? 0 : 1;
}
