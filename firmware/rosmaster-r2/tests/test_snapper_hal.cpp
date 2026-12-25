// Snapper's hardware seams under the real Application: each sensor must reach the
// safety manager, and no command may reach a motor or servo pin.

#include "host_hal.hpp"
#include "snapper_hal.hpp"

#include "r2/application/runner.hpp"
#include "r2/drivers/clock_tree.hpp"
#include "r2/drivers/device_store.hpp"
#include "r2/drivers/uart.hpp"
#include "r2/protocol/command_ack.hpp"
#include "r2/protocol/imu_report.hpp"
#include "r2/protocol/robot_state.hpp"
#include "r2/protocol/session.hpp"

#include <algorithm>
#include <array>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <map>
#include <optional>
#include <string>
#include <vector>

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
    bool lsi_works{true};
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
        if (a == reg::kRccStatus) {  // the oscillator is ready at once
            return words[a] | (lsi_works ? (words[a] & 1U) << 1U : 0U);
        }
        return words[a];
    }
    void write(const std::uintptr_t a, const std::uint32_t v) {
        if (a == reg::kExti + reg::kExtiPr) {  // writing 1 clears
            words[a] &= ~v;
            return;
        }
        if (a == reg::kRccStatus && (v & 1U << 24U) != 0U) {
            words[a] = v & 0x00FF'FFFFU;  // forgets the reset causes
            return;
        }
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
    snapper::Hal<Board> hal{board, 8'000'000U, 8'000'000U};
    app_test::TestTransport link;
    std::array<std::uint8_t, r2::protocol::kMacKeySize> key{{1U}};
    std::optional<r2::application::Application> app;
    r2::application::RunnerState runner;
    std::uint32_t sequence{r2::protocol::kSessionFirstSequence};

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
        app.emplace(hal.bundle(link),
                    app_test::make_config(calibrated ? app_test::calibrated_platform()
                                                     : r2::application::factory_defaults()));
        app->initialize();
        app->begin_session(key, key);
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
        send(app_test::make_motion_frame(key, ++sequence, hal.clock().now_us(), 0.5F, 0.5F, 1U, true));
        send(app_test::make_control_frame(key, r2::protocol::MessageType::arm, ++sequence,
                                          hal.clock().now_us()));
        send(app_test::make_control_frame(key, r2::protocol::MessageType::activate, ++sequence,
                                          hal.clock().now_us()));
        send(app_test::make_motion_frame(key, ++sequence, hal.clock().now_us(), 0.5F, 0.5F, 1U, true));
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
    int cycles = 4;
    while (cycles < 200 && !rig.latched(Fault::encoder_implausible)) {
        rig.drive();
        cycles += 4;
    }
    check(cycles <= 100, "locked wheels do not turn, which is a fault within a second");
    check(rig.app->safety_state() == SafetyState::fault_latched && !rig.board.actuated,
          "with no bypass for the lock");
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

void test_supply_and_watchdog_are_measured() {
    const auto faults = [](const auto& before, const auto& after) {
        Rig rig;
        before(rig.board.words, rig.board);
        (void)rig.boot(true);
        rig.cycle(3);
        after(rig.board.words, rig.board);
        rig.cycle(3);
        check(!rig.board.actuated, "nothing was driven");
        return (rig.latched(Fault::brownout) ? 1 : 0) +
               (rig.latched(Fault::watchdog_precursor) ? 2 : 0);
    };
    const auto nothing = [](auto&, Board&) {};
    constexpr std::uint32_t kLine = 1U << 16U;
    check(faults(nothing, nothing) == 0, "a good supply and watchdog");
    check(faults(nothing, [](auto& words, Board&) { words[reg::kPowerStatus] = 4U; }) == 1,
          "a low supply is a brownout");
    check(faults(nothing, [](auto& words, Board&) { words[reg::kExti + reg::kExtiPr] = kLine; }) == 1,
          "so is a dip between two cycles");
    check(faults([](auto& words, Board&) { words[reg::kExti + reg::kExtiPr] = kLine; }, nothing) == 0,
          "an edge from before the detector was on is not");
    check(faults(nothing, [](auto& words, Board&) { words[reg::kPowerControl] = 0U; }) == 1,
          "a detector that is off is not a good supply");
    check(faults([](auto& words, Board&) { words[reg::kRccStatus] = 1U << 29U; }, nothing) == 2,
          "a reset by the watchdog is a fault");
    check(faults([](auto& words, Board&) { words[reg::kRccStatus] = 1U << 26U | 1U << 27U; },
                 nothing) == 0,
          "a power-up or RESET is not");
    check(faults([](auto&, Board& board) { board.lsi_works = false; }, nothing) == 2,
          "a watchdog without its oscillator is a fault");
    check(faults(nothing, [](auto& words, Board&) {
              words[reg::kIwdg + reg::kIwdgReload] = 4'095U;
          }) == 2,
          "so are settings that changed");

    // The next reset clears the cause.
    Board board;
    board.words[reg::kRccStatus] = 1U << 29U;
    r2::drivers::WatchdogStm32<Board> first{board};
    check(first.start() && !first.healthy(), "the watchdog caused this reset");
    r2::drivers::WatchdogStm32<Board> second{board};
    check(second.start() && second.healthy(), "but not the next one");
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
    snapper::Hal<Board> hal{stuck, 8'000'000U, 8'000'000U};
    check(!hal.initialize() && !stuck.actuated, "no watchdog, no start");
}

void test_buzzer() {
    r2::drivers::Alerts alerts;
    std::string pattern;
    for (int cycle = 0; cycle < 80; ++cycle) {
        const bool on = alerts.update(1U, false);
        if (cycle % 10 == 5) {
            pattern += on ? '#' : '.';
        }
    }
    check(pattern == "#.#.#...", "a new fault beeps three times, then stays quiet");
    int cycles_on = 0;
    for (int cycle = 0; cycle < 1'000; ++cycle) {
        cycles_on += alerts.update(1U, true) ? 1 : 0;
    }
    check(cycles_on == 60, "a low battery beeps every five seconds");

    Rig rig;
    (void)rig.boot(false);
    constexpr auto kOn = reg::kGpioC + reg::kBsrr;
    rig.cycle();
    rig.hal.sound_alerts(*rig.app);
    check(rig.board.words[kOn] == 0U, "a board without calibration is silent");
    rig.board.key_down = true;
    rig.cycle();
    rig.hal.sound_alerts(*rig.app);
    check(rig.board.words[kOn] == 0x20U && !rig.board.actuated, "the stop key beeps");
}

void test_clock_does_not_wrap() {
    Board board;
    r2::drivers::TickClockStm32<Board> clock{board, 0xFFFF'FFFFU};
    const auto before = clock.now_us();
    clock.on_millisecond();
    check(clock.now_us() == before + 1'000U, "time continues past 32 bits");
}

// A session on the Application itself, with a board clock that starts at 1 s.
struct Session {
    struct Wire final : r2::hal::Transport {
        std::vector<r2::protocol::EncodedFrame> in, out;
        std::size_t read(std::uint8_t* to, const std::size_t capacity) noexcept override {
            if (in.empty() || in.front().length > capacity) {
                return 0U;
            }
            const auto frame = in.front();
            in.erase(in.begin());
            std::copy_n(frame.bytes.begin(), frame.length, to);
            return frame.length;
        }
        bool write(const std::uint8_t* from, const std::size_t length) noexcept override {
            r2::protocol::EncodedFrame frame{};
            std::copy_n(from, length, frame.bytes.begin());
            frame.length = length;
            out.push_back(frame);
            return true;
        }
    } wire;
    app_test::TestClock clock;
    app_test::TestMotors motors;
    app_test::TestSteering steering;
    app_test::TestEncoders encoders;
    app_test::TestImu imu;
    app_test::TestBattery battery;
    app_test::TestEstop stop;
    app_test::TestWatchdog watchdog;
    app_test::TestSupply supply;
    std::array<std::uint8_t, r2::protocol::kMacKeySize> up{{2U}}, down{{3U}};
    std::optional<r2::application::Application> app;

    Session() {
        imu.sample_ = app_test::healthy_imu();
        battery.sample_ = app_test::healthy_battery();
        app.emplace(r2::application::HalBundle{clock, motors, steering, encoders, imu, battery,
                                               stop, watchdog, wire, supply},
                    app_test::make_config(app_test::calibrated_platform()));
        app->initialize();
        app->begin_session(up, down);
        app->tick(0.01);
    }
    // Deliver one command made age_us ago and return its acknowledged result.
    int send(const r2::protocol::MessageType type, const std::uint32_t sequence,
             const std::uint64_t age_us, const float velocity = 0.5F) {
        r2::protocol::Frame frame{};
        frame.type = type;
        frame.sequence = sequence;
        clock.advance(10'000U);
        frame.source_time_us = clock.now_ - age_us;
        if (type == r2::protocol::MessageType::motion_command) {
            frame.payload_length = 28U;
            app_test::put_u32_le(&frame.payload[0], 40U + sequence);
            app_test::put_u32_le(&frame.payload[4], 100'000U);
            app_test::put_f32_le(&frame.payload[8], velocity);
            frame.payload[24] = 1U;
        }
        r2::protocol::EncodedFrame encoded{};
        check(r2::protocol::encode_authenticated(frame, up, encoded), "encode a command");
        wire.in.push_back(encoded);
        wire.out.clear();
        app->tick(0.01);
        r2::protocol::Frame reply{};
        r2::protocol::CommandAck ack{};
        if (wire.out.size() != 1U ||
            r2::protocol::decode_authenticated(wire.out[0].bytes.data(), wire.out[0].length, down,
                                               reply) != r2::protocol::DecodeStatus::ok ||
            r2::protocol::decode_command_ack(reply.payload.data(), reply.payload_length, ack) !=
                r2::protocol::AckDecodeStatus::ok ||
            ack.received_sequence != sequence) {
            return -1;
        }
        return static_cast<int>(ack.result);
    }
};

void test_session_commands() {
    using r2::protocol::AckResult;
    using r2::protocol::MessageType;
    const auto is = [](const int got, const AckResult want) {
        return got == static_cast<int>(want);
    };
    Session session;
    check(is(session.send(MessageType::arm, 3U, 0U), AckResult::accepted), "arm");
    check(is(session.send(MessageType::activate, 4U, 0U), AckResult::disarmed) &&
              session.app->safety_state() == SafetyState::armed,
          "activation needs a fresh command first");
    check(is(session.send(MessageType::motion_command, 5U, 0U), AckResult::disarmed),
          "a command before activation is held, not run");
    check(is(session.send(MessageType::activate, 6U, 0U), AckResult::accepted), "activate");
    check(is(session.send(MessageType::motion_command, 7U, 30'000U), AckResult::accepted), "drive");
    check(is(session.send(MessageType::motion_command, 8U, 0U, 9.0F), AckResult::clamped),
          "too fast is reported as clamped");
    check(session.motors.output_enabled(), "the motors run");

    check(is(session.send(MessageType::motion_command, 8U, 0U), AckResult::replay) &&
              is(session.send(MessageType::motion_command, 5U, 0U), AckResult::replay),
          "an old sequence number is a replay");
    check(is(session.send(MessageType::motion_command, 9U, 150'000U), AckResult::stale),
          "a command held back on the wire is stale");
    check(is(session.send(MessageType::motion_command, 10U, UINT64_MAX), AckResult::stale),
          "a command from the future is refused");
    // Command 8 was made about 40 ms ago; refused ones must not keep it alive.
    for (std::uint32_t i = 0U; i < 8U; ++i) {
        (void)session.send(MessageType::motion_command, 11U + i, 150'000U);
    }
    check(session.app->safety_state() != SafetyState::active, "stale commands do not feed the timeout");

    Session next;
    (void)next.send(MessageType::arm, 3U, 0U);
    (void)next.send(MessageType::motion_command, 4U, 0U);
    (void)next.send(MessageType::activate, 5U, 0U);
    check(next.app->safety_state() == SafetyState::active, "active again");
    const auto old_key = next.up;
    next.up[0] = 9U;
    next.app->begin_session(next.up, next.down);
    check(next.app->safety_state() == SafetyState::controlled_stop && !next.app->command_held(),
          "a new session stops the old one");
    next.up = old_key;
    check(next.send(MessageType::motion_command, 50U, 0U) == -1, "and its key is dead");
}

void test_nothing_is_accepted_without_a_session() {
    using r2::protocol::MessageType;
    // Never opened, and ended: with the zero key, the last key and any other.
    for (const bool opened : {false, true}) {
        for (const std::uint8_t guess : std::array<std::uint8_t, 3U>{{0U, 2U, 7U}}) {
            Session board;
            if (opened) {
                check(board.send(MessageType::arm, 3U, 0U) == 0, "armed in the session");
                board.app->end_session();
                board.app->tick(0.01);
            } else {
                board.app.emplace(
                    r2::application::HalBundle{board.clock, board.motors, board.steering,
                                               board.encoders, board.imu, board.battery,
                                               board.stop, board.watchdog, board.wire, board.supply},
                    app_test::make_config(app_test::calibrated_platform()));
                board.app->initialize();
            }
            check(board.app->safety_state() == SafetyState::standby, "standby without a session");
            board.up = {{guess}};
            std::uint32_t sequence = 10U;
            for (const auto type : {MessageType::arm, MessageType::motion_command,
                                    MessageType::activate, MessageType::motion_command,
                                    MessageType::disarm}) {
                check(board.send(type, sequence++, 0U) == -1 && board.wire.out.empty(),
                      "no answer without a session");
                check(board.app->safety_state() == SafetyState::standby &&
                          !board.app->command_held() && !board.motors.output_enabled(),
                      "and no effect");
            }
            check(board.wire.in.empty(), "the frames were taken off the link");
        }
    }

    // Ending a session while driving stops the robot, whatever still arrives.
    Session board;
    (void)board.send(MessageType::arm, 3U, 0U);
    (void)board.send(MessageType::motion_command, 4U, 0U);
    (void)board.send(MessageType::activate, 5U, 0U);
    (void)board.send(MessageType::motion_command, 6U, 0U);
    check(board.app->safety_state() == SafetyState::active, "driving");
    board.app->end_session();
    for (std::uint32_t i = 0U; i < 50U; ++i) {
        (void)board.send(MessageType::motion_command, 7U + i, 0U);
    }
    check(board.app->safety_state() == SafetyState::standby && !board.motors.output_enabled(),
          "a session that ends stops the drive");
}

void test_robot_state_report() {
    Session session;
    session.battery.sample_.voltage_v = 11.1F;
    for (int tick = 0; tick < 500; ++tick) {
        session.app->tick(0.01);  // the reported voltage is an average
    }
    session.wire.out.clear();
    session.encoders.sample_.left_count = -2;
    session.stop.asserted_ = true;
    session.app->tick(0.01);
    session.app->send_robot_state();
    r2::protocol::Frame frame{};
    check(session.wire.out.size() == 1U &&
              r2::protocol::decode_authenticated(session.wire.out[0].bytes.data(),
                                                 session.wire.out[0].length, session.down,
                                                 frame) == r2::protocol::DecodeStatus::ok &&
              frame.type == r2::protocol::MessageType::robot_state && frame.payload_length == 32U &&
              frame.source_time_us == session.clock.now_,
          "a report is authenticated and carries board time");
    const auto& p = frame.payload;
    check(p[0] == 1U && p[1] == 6U && p[2] == 0U && (p[4] & 1U) == 1U && (p[8] & 1U) == 1U,
          "it names the stop key fault");
    check(p[12] == 0xFEU && p[15] == 0xFFU && p[20] == 0U && p[24] == 0x5CU && p[25] == 0x2BU &&
              p[28] == 0xFFU && p[29] == 0xFFU,
          "counts, speed, battery millivolts and no command");

    check(r2::protocol::to_milli(NAN) == INT16_MIN && r2::protocol::to_milli(99.0) == 32'767,
          "unknown and saturated speeds");
}

void test_imu_report() {
    Session session;
    session.imu.sample_.acceleration_mps2[2] = -9.5F;
    session.imu.sample_.angular_velocity_rad_s[0] = 0.25F;
    session.app->tick(0.01);
    session.wire.out.clear();
    session.app->send_imu();
    r2::protocol::Frame frame{};
    check(session.wire.out.size() == 1U &&
              r2::protocol::decode_authenticated(session.wire.out[0].bytes.data(),
                                                 session.wire.out[0].length, session.down,
                                                 frame) == r2::protocol::DecodeStatus::ok &&
              frame.type == r2::protocol::MessageType::imu && frame.payload_length == 32U,
          "an IMU report is authenticated");
    float z = 0.0F;
    float roll = 0.0F;
    std::memcpy(&z, frame.payload.data() + 12U, 4U);
    std::memcpy(&roll, frame.payload.data() + 16U, 4U);
    check(frame.payload[0] == 1U && frame.payload[1] == 1U && z == -9.5F && roll == 0.25F,
          "with the reading of the last tick");

    r2::protocol::ImuReport bad{};
    bad.valid = true;
    bad.rotation_rad_s[1] = NAN;
    check(r2::protocol::encode_imu_report(bad)[1] == 0U, "a reading that is not finite is absent");
}

struct FlashBus {
    std::map<std::uintptr_t, std::uint32_t> words;
    bool writable{true};
    std::uint32_t read(const std::uintptr_t a) {
        if (a == reg::kFlash + reg::kFlashSr) {
            return 0x20U;
        }
        const auto found = words.find(a);
        return found != words.end() ? found->second : (a >= 0x4000'0000U ? 0U : 0xFFFF'FFFFU);
    }
    void write(const std::uintptr_t a, const std::uint32_t v) {
        words[a] = v;
        if (a == reg::kFlash + reg::kFlashKeyr && v == 0xCDEF'89ABU) {
            words[reg::kFlash + reg::kFlashCr] = 0U;
        }
    }
    void write16(const std::uintptr_t a, const std::uint16_t v) {
        if (writable && words[reg::kFlash + reg::kFlashCr] == 1U) {
            const std::uintptr_t word = a & ~std::uintptr_t{3U};
            const unsigned shift = (a & 2U) != 0U ? 16U : 0U;
            words[word] = (read(word) & ~(0xFFFFU << shift)) |
                          (static_cast<std::uint32_t>(v) << shift);
        }
    }
};

void test_device_store() {
    FlashBus bus;
    bus.words[reg::kFlash + reg::kFlashCr] = 0x80U;
    std::array<std::uint8_t, 32U> key{};
    check(!r2::drivers::read_device_key(bus, key), "a blank page has no key");
    check(r2::drivers::reserve_boot(bus) == 1U && r2::drivers::reserve_boot(bus) == 2U &&
              r2::drivers::reserve_boot(bus) == 3U,
          "each boot number is used once");
    bus.writable = false;
    check(r2::drivers::reserve_boot(bus) == 0U, "a write that did not stick gives no number");
    bus.writable = true;
    bus.words[r2::drivers::kBootJournal + 8U] = 0U;
    check(r2::drivers::reserve_boot(bus) == 0U, "a journal with a hole is refused");
    for (std::uint32_t i = 0U; i < 512U; ++i) {
        bus.words[r2::drivers::kBootJournal + 4U * i] = 0U;
    }
    check(r2::drivers::reserve_boot(bus) == 0U, "a full journal is refused");

    std::array<std::uint8_t, 72U> record{{'K', 'R', '2', 'K', 'E', 'Y', '0', '1', 5U, 6U}};
    namespace crypto = r2::protocol::internal;
    crypto::Sha256Ctx context{};
    crypto::sha256_init(context);
    crypto::sha256_update(context, record.data(), 40U);
    const auto digest = crypto::sha256_finalize(context);
    std::copy(digest.begin(), digest.end(), record.begin() + 40);
    for (std::size_t i = 0U; i < record.size(); i += 4U) {
        std::uint32_t word = 0U;
        std::memcpy(&word, &record[i], 4U);
        bus.words[r2::drivers::kKeyRecord + i] = word;
    }
    check(r2::drivers::read_device_key(bus, key) && key[0] == 5U && key[1] == 6U, "a key is read");
    bus.words[r2::drivers::kKeyRecord + 12U] ^= 1U;
    check(!r2::drivers::read_device_key(bus, key), "a damaged key is refused");
}

void test_clock_and_uart() {
    Board board;
    check(!r2::drivers::start_core_clock(board), "a PLL that never locks is reported");
    check((board.words[reg::kRccControl] & 0x0009'0000U) == 0U &&
              (board.words[reg::kRccConfig] & 0x003F'0000U) == 0x003C'0000U,
          "a dead crystal falls back to the internal oscillator");
    board.words[reg::kRccControl] = 0x0202'0000U;  // crystal and PLL ready
    (void)r2::drivers::start_core_clock(board);
    check((board.words[reg::kRccControl] & 0x0109'0000U) == 0x0109'0000U &&
              (board.words[reg::kRccConfig] & 0x003F'0000U) == 0x0019'0000U,
          "a running crystal is used and monitored");

    r2::drivers::UartStm32<Board> uart{board};
    uart.initialize(64'000'000U);
    constexpr auto kSr = reg::kUsart1 + reg::kUsartSr;
    constexpr auto kDr = reg::kUsart1 + reg::kUsartDr;
    constexpr auto kCr1 = reg::kUsart1 + reg::kUsartCr1;
    check(board.words[reg::kUsart1 + reg::kUsartBrr] == 556U, "115200 baud at 64 MHz");
    const auto receive = [&](const std::uint32_t status, const std::uint32_t byte) {
        board.words[kSr] = status;
        board.words[kDr] = byte;
        uart.on_interrupt();
    };
    std::uint8_t byte = 0U;
    bool gap = false;
    receive(0x20U, 0x41U);
    receive(0x28U, 0x42U);  // overrun
    receive(0x20U, 0x43U);
    check(uart.read(byte, gap) && byte == 0x41U && !gap, "a byte arrives");
    check(uart.read(byte, gap) && byte == 0x43U && gap, "a lost byte is marked");
    check(!uart.read(byte, gap), "then the port is empty");
    for (int i = 0; i < 600; ++i) {
        receive(0x20U, 0x44U);
    }
    int stored = 0;
    while (uart.read(byte, gap)) {
        ++stored;
    }
    check(stored == 511, "a flood does not overwrite unread bytes");

    const std::array<std::uint8_t, 700U> data{{7U, 8U}};
    check(uart.write(data.data(), 2U) && (board.words[kCr1] & 0x80U) != 0U, "sending is queued");
    check(!uart.write(data.data(), 768U) && uart.write(data.data(), 700U) &&
              !uart.write(data.data(), 100U),
          "a frame that does not fit is dropped whole");
    receive(0x80U, 0U);
    check(board.words[kDr] == 7U, "first byte");
    receive(0x80U, 0U);
    check(board.words[kDr] == 8U, "second byte");
    for (int i = 0; i < 701; ++i) {
        receive(0x80U, 0U);
    }
    check((board.words[kCr1] & 0x80U) == 0U, "the interrupt stops when nothing is left");
}

}  // namespace

int main() {
    test_image_configuration_refuses_to_arm();
    test_locked_even_when_active();
    test_sensors_reach_the_safety_manager();
    test_supply_and_watchdog_are_measured();
    test_loop_feeds_the_watchdog_and_checks_its_pace();
    test_buzzer();
    test_clock_does_not_wrap();
    test_session_commands();
    test_nothing_is_accepted_without_a_session();
    test_robot_state_report();
    test_imu_report();
    test_device_store();
    test_clock_and_uart();
    if (failures == 0) {
        std::puts("snapper HAL tests passed");
    }
    return failures == 0 ? 0 : 1;
}
