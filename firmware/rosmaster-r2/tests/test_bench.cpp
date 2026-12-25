// Host tests for the bench drivers, pulse limits and the drive bench peer.

#include "peer.hpp"
#include "pulse_control.hpp"

#include "r2/drivers/battery.hpp"
#include "r2/drivers/encoders.hpp"
#include "r2/drivers/imu_icm20948.hpp"
#include "r2/drivers/motor_bridge.hpp"
#include "r2/drivers/servo.hpp"
#include "r2/drivers/stop_key.hpp"

#include <array>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <map>

namespace {

int failures = 0;
void check(const bool ok, const char* what) {
    if (!ok) {
        ++failures;
        std::fprintf(stderr, "FAIL: %s\n", what);
    }
}

namespace reg = r2::drivers::reg;

// Memory with the GPIO set/reset side effects.
struct FakeBus {
    std::map<std::uintptr_t, std::uint32_t> words;
    std::uint32_t read(const std::uintptr_t a) { return words[a]; }
    void write(const std::uintptr_t a, const std::uint32_t v) {
        words[a] = v;
        for (const auto port : {reg::kGpioB, reg::kGpioC}) {
            if (a == port + reg::kBrr) {
                words[port + 0x0CU] &= ~v;
            }
            if (a == port + reg::kBsrr) {
                words[port + 0x0CU] |= v;
            }
        }
    }
};

bool pins_held_low(FakeBus& bus) {
    return (bus.words[reg::kGpioC] >> 24U) == 0x22U && (bus.words[reg::kGpioB] & 0xFFU) == 0x22U &&
           (bus.words[reg::kGpioC + 0x0CU] & 0xC0U) == 0U &&
           (bus.words[reg::kGpioB + 0x0CU] & 0x3U) == 0U &&
           bus.words[reg::kTim8 + reg::kBdtr] == 0U && bus.words[reg::kTim1 + reg::kBdtr] == 0U;
}

void test_motor_bridge() {
    FakeBus bus;
    bus.words[reg::kGpioC] = 0x4444'4444U;
    bus.words[reg::kGpioB] = 0x4444'4444U;
    bus.words[reg::kAfioMapr] = 0x0100U;  // the encoder remap must survive
    r2::drivers::MotorBridgeStm32<FakeBus> bridge{bus, 8'000'000U, 8'191};
    bridge.initialize();
    check(pins_held_low(bus) && !bridge.output_enabled(), "motor pins are low after init");
    check(bus.words[reg::kAfioMapr] == 0x0200'0140U, "remap keeps encoder pins and SWD");
    check((bus.words[reg::kTim1 + reg::kCcer] & 0x0010U) == 0U, "TIM1 never drives PA9");
    check(bus.words[reg::kTim8 + reg::kArr] == 399U, "20 kHz at 8 MHz");

    bridge.set_duty_q15(4'096, 0);
    check(bus.words[reg::kTim8 + reg::kCcr1] == 50U && bus.words[reg::kTim8 + reg::kCcr2] == 0U &&
              bus.words[reg::kTim1 + reg::kCcr2] == 0U && bus.words[reg::kTim1 + reg::kCcr3] == 0U,
          "positive M1 drives only input A");
    check((bus.words[reg::kGpioC] >> 24U) == 0xAAU && (bus.words[reg::kGpioC] & 0xFFFFFFU) == 0x444444U,
          "only the motor pins change mode");
    bridge.set_duty_q15(0, -32'768);
    check(bus.words[reg::kTim8 + reg::kCcr1] == 0U && bus.words[reg::kTim1 + reg::kCcr2] == 0U &&
              bus.words[reg::kTim1 + reg::kCcr3] == 99U,
          "full-scale negative M4 is capped on input B");
    bridge.disable();
    check(pins_held_low(bus) && !bridge.output_enabled(), "disable holds every input low");
}

void test_motor_calibration() {
    FakeBus bus;
    // 400 ticks a period; the wheels start to turn at 25 %, the cap is 50 %.
    r2::drivers::MotorBridgeStm32<FakeBus> bridge{
        bus, 8'000'000U, 16'384, {true, false, 8'192, true}};
    bridge.initialize();
    const auto compares = [&](const std::uint32_t m1a, const std::uint32_t m1b,
                              const std::uint32_t m4a, const std::uint32_t m4b) {
        return bus.words[reg::kTim8 + reg::kCcr1] == m1a &&
               bus.words[reg::kTim8 + reg::kCcr2] == m1b &&
               bus.words[reg::kTim1 + reg::kCcr2] == m4a &&
               bus.words[reg::kTim1 + reg::kCcr3] == m4b;
    };
    bridge.set_duty_q15(1, 1);
    check(compares(0U, 100U, 100U, 0U), "the smallest forward request starts at the deadband");
    bridge.set_duty_q15(-16'384, 32'767);
    check(compares(150U, 0U, 200U, 0U), "requests scale from the deadband to the cap");
    bridge.set_duty_q15(0, 0);
    check(compares(400U, 400U, 400U, 400U), "zero duty brakes with both inputs high");
    bridge.disable();
    check(pins_held_low(bus), "disable still holds every input low");

    r2::drivers::MotorBridgeStm32<FakeBus> locked{
        bus, 8'000'000U, 0, {true, false, 8'192, false}};
    locked.initialize();
    locked.set_duty_q15(32'767, 32'767);
    check(compares(0U, 0U, 0U, 0U), "a deadband never exceeds the cap");
}

void test_servo() {
    FakeBus bus;
    bus.words[reg::kGpioC] = 0x4444'4444U;
    r2::drivers::ServoStm32<FakeBus> servo{bus, 8'000'000U, {1'200U, 1'800U}};
    servo.initialize();
    servo.set_pulse_us(1'500U);
    check(!servo.running(), "no pulse before an output is selected");
    check(!servo.select(0U) && !servo.select(5U), "only S1..S4 exist");
    check(servo.select(1U) && bus.words[reg::kGpioC] == 0x4444'2444U, "S1 is PC3 only");
    servo.set_pulse_us(3'000U);
    check(servo.running() && !servo.select(2U), "output cannot change while running");
    servo.on_timer_interrupt();
    check((bus.words[reg::kGpioC + 0x0CU] & 0x8U) != 0U && bus.words[reg::kTim7 + reg::kArr] == 1'799U,
          "pulse is clamped to the limit");
    servo.disable();
    check((bus.words[reg::kGpioC + 0x0CU] & 0x8U) != 0U, "a started pulse finishes");
    servo.on_timer_interrupt();
    check((bus.words[reg::kGpioC + 0x0CU] & 0x8U) == 0U && bus.words[reg::kTim7 + reg::kArr] == 18'199U,
          "the frame stays 20 ms");
    servo.on_timer_interrupt();
    check(!servo.running() && bus.words[reg::kTim7 + reg::kCr1] == 0U, "then the timer stops");
}

struct FixedClock final : r2::hal::MonotonicClock {
    [[nodiscard]] std::uint64_t now_us() const noexcept override { return 7U; }
};

void test_encoders() {
    FakeBus bus;
    const FixedClock clock;
    r2::drivers::EncoderBankStm32<FakeBus> encoders{bus, clock};
    encoders.initialize();
    bus.words[reg::kTim2 + reg::kCnt] = 0xFFFEU;
    bus.words[reg::kTim3 + reg::kCnt] = 3U;
    const auto first = encoders.snapshot();
    check(first.left_delta == 2 && first.right_delta == -3, "counts wrap and use the stock sign");
    bus.words[reg::kTim2 + reg::kCnt] = 0xFFF0U;
    check(encoders.snapshot().left_count == 16, "counts accumulate");
}

struct TestClock final : r2::hal::MonotonicClock {
    std::uint64_t now{0U};
    [[nodiscard]] std::uint64_t now_us() const noexcept override { return now; }
};

// ADC1: calibration bits clear themselves unless stuck.
struct AdcBus {
    std::map<std::uintptr_t, std::uint32_t> words;
    bool stuck{false};
    std::uint32_t read(const std::uintptr_t a) {
        if (a == reg::kAdc1 + reg::kAdcCr2 && !stuck) {
            return words[a] & ~0x0CU;
        }
        if (a == reg::kAdc1 + reg::kAdcDr) {
            words[reg::kAdc1 + reg::kAdcSr] = 0U;
        }
        return words[a];
    }
    void write(const std::uintptr_t a, const std::uint32_t v) { words[a] = v; }
    void finish(const std::uint32_t raw) {
        words[reg::kAdc1 + reg::kAdcDr] = raw;
        words[reg::kAdc1 + reg::kAdcSr] = 2U;
    }
};

void test_battery() {
    AdcBus bus;
    bus.words[reg::kGpioC] = 0x4444'4444U;
    TestClock clock;
    r2::drivers::BatteryMonitorStm32<AdcBus> battery{bus, clock, 72'000'000U};
    check(battery.initialize(), "ADC calibrates");
    check(bus.words[reg::kGpioC] == 0x4440'4444U, "only PC4 becomes analog");
    check(bus.words[reg::kRccConfig] == 0x8000U, "ADC clock is 12 MHz at 72 MHz");
    check(!battery.sample().voltage_valid, "no reading before the first conversion");
    bus.finish(3'000U);
    const auto good = battery.sample();
    check(good.voltage_valid && std::fabs(good.voltage_v - 9.74F) < 0.01F, "3000 counts is 9.74 V");
    check(!good.current_valid && !good.temperature_valid, "no other channels are claimed");
    clock.now = 200'000U;
    check(!battery.sample().voltage_valid, "an old reading expires");
    bus.finish(4'095U);
    check(!battery.sample().voltage_valid, "a full-scale reading is not trusted");
    AdcBus broken;
    broken.stuck = true;
    r2::drivers::BatteryMonitorStm32<AdcBus> dead{broken, clock, 8'000'000U};
    check(!dead.initialize() && !dead.sample().voltage_valid, "a dead ADC never reads valid");
}

// An ICM-20948 behind SPI2.
struct ImuBus {
    std::map<std::uintptr_t, std::uint32_t> words;
    std::map<unsigned, std::uint8_t> chip;  // bank << 8 | register
    unsigned bank{0U};
    bool first{true};
    bool noisy{true};
    bool ignores_setup{false};
    bool silent{false};
    std::uint8_t command{0U};
    std::uint8_t reply{0U};
    ImuBus() { chip[0U] = 0xEAU; }

    std::uint32_t read(const std::uintptr_t a) {
        if (a == reg::kSpi2 + reg::kSpiSr) {
            return silent ? 0U : 3U;
        }
        return a == reg::kSpi2 + reg::kSpiDr ? reply : words[a];
    }
    void write(const std::uintptr_t a, const std::uint32_t v) {
        words[a] = v;
        if (a == reg::kGpioB + reg::kBsrr && v == 0x1000U) {
            first = true;
        }
        if (a != reg::kSpi2 + reg::kSpiDr) {
            return;
        }
        if (first) {
            command = static_cast<std::uint8_t>(v);
            first = false;
            return;
        }
        const unsigned address = command & 0x7FU;
        const unsigned key = bank << 8U | address;
        if ((command & 0x80U) != 0U) {
            reply = chip[key];
            if (noisy && key == 0x2EU) {
                ++chip[key];
            }
        } else if (address == 0x7FU) {
            bank = v >> 4U;
        } else if (key == 0x06U && v == 0x80U) {
            chip[key] = 0x41U;
        } else if (!(ignores_setup && bank == 2U)) {
            chip[key] = static_cast<std::uint8_t>(v);
        }
        command = static_cast<std::uint8_t>(command + 1U);
    }
};

using Imu = r2::drivers::ImuIcm20948<ImuBus>;

void run_imu(Imu& imu, TestClock& clock, const unsigned milliseconds) {
    for (unsigned i = 0U; i < milliseconds; ++i) {
        clock.now += 1'000U;
        (void)imu.sample();
    }
}

void test_imu() {
    using r2::drivers::ImuState;
    TestClock clock;
    ImuBus bus;
    bus.words[reg::kGpioB + reg::kCrh] = 0x4444'4444U;
    Imu imu{bus, clock, 36'000'000U};
    imu.initialize();
    check(bus.words[reg::kGpioB + reg::kCrh] == 0xB4B3'4444U, "only the SPI2 pins change");
    check((bus.words[reg::kSpi2 + reg::kSpiCr1] & 0x38U) == 0x10U, "SPI runs at 4.5 MHz");
    check(!imu.sample().valid, "no sample while the chip resets");
    run_imu(imu, clock, 160U);
    check(imu.state() == ImuState::running && imu.who_am_i() == 0xEAU, "the chip starts");
    bus.chip[0x31U] = 0x08U;  // 1 g on z
    bus.chip[0x33U] = 0xFFU;  // -1 count on gyro x
    bus.chip[0x34U] = 0xFFU;
    const auto sample = imu.sample();
    check(sample.valid && std::fabs(sample.acceleration_mps2[2] - 9.80665F) < 0.001F, "2048 counts is 1 g");
    check(std::fabs(sample.angular_velocity_rad_s[0] + 0.001064F) < 0.00001F, "gyro sign and scale");

    bus.noisy = false;
    run_imu(imu, clock, 40U);
    check(imu.state() == ImuState::frozen && !imu.sample().valid, "a frozen chip is invalid");
    bus.noisy = true;
    run_imu(imu, clock, 1'200U);
    check(imu.sample().valid, "and recovers after a restart");

    bus.silent = true;
    clock.now += 1'000U;
    check(!imu.sample().valid, "a dead SPI port is invalid");

    ImuBus wrong;
    wrong.chip[0U] = 0x71U;
    Imu other{wrong, clock, 8'000'000U};
    other.initialize();
    run_imu(other, clock, 300U);
    check(other.state() == ImuState::absent && other.who_am_i() == 0x71U && !other.sample().valid,
          "a different chip is named and refused");

    ImuBus stubborn;
    stubborn.ignores_setup = true;
    Imu unset{stubborn, clock, 8'000'000U};
    unset.initialize();
    run_imu(unset, clock, 300U);
    check(unset.state() == ImuState::misconfigured, "settings are read back");
}

void test_stop_key() {
    FakeBus bus;
    bus.words[reg::kGpioD] = 0x4444'4444U;
    bus.words[reg::kGpioD + reg::kIdr] = 4U;
    r2::drivers::StopKeyStm32<FakeBus> key{bus};
    key.initialize();
    check(bus.words[reg::kGpioD] == 0x4444'4844U && bus.words[reg::kGpioD + reg::kBsrr] == 4U,
          "PD2 is an input with a pull-up");
    const auto press = [&](const int milliseconds) {
        bus.words[reg::kGpioD + reg::kIdr] = 0U;
        for (int i = 0; i < milliseconds; ++i) {
            key.on_millisecond();
        }
        bus.words[reg::kGpioD + reg::kIdr] = 4U;
        key.on_millisecond();
    };
    press(2);
    press(2);
    check(!key.asserted(), "contact noise is ignored");
    press(3);
    check(key.asserted(), "a press stays asserted after release");
}

struct Rig {
    FakeBus bus;
    r2::drivers::MotorBridgeStm32<FakeBus> motors{bus, 8'000'000U, 8'191};
    r2::drivers::ServoStm32<FakeBus> servo{bus, 8'000'000U, {1'200U, 1'800U}};
    drive_bench::PulseControl<r2::drivers::ServoStm32<FakeBus>> control{motors, servo};
    Rig() {
        motors.initialize();
        servo.initialize();
    }
    drive_bench::Result start(const drive_bench::Pulse& pulse) { return control.start(pulse); }
    void stop() { control.stop(); }
};

void test_pulse_limits() {
    using drive_bench::Result;
    using drive_bench::Target;
    Rig rig;
    check(rig.start({Target::m1, 100, 200U}) == Result::accepted && rig.motors.output_enabled(),
          "a small motor pulse runs");
    for (int i = 0; i < 199; ++i) {
        rig.control.on_millisecond();
    }
    check(rig.motors.output_enabled(), "it runs for its duration");
    rig.control.on_millisecond();
    check(!rig.motors.output_enabled() && pins_held_low(rig.bus), "and stops at its deadline");

    for (const drive_bench::Pulse& bad :
         {drive_bench::Pulse{Target::m1, 551, 200U}, drive_bench::Pulse{Target::m4, -551, 200U},
          drive_bench::Pulse{Target::m1, 100, 1'001U}, drive_bench::Pulse{Target::m1, 100, 0U},
          drive_bench::Pulse{Target::s1, 1'199, 200U}, drive_bench::Pulse{Target::s4, 1'801, 200U}}) {
        check(rig.start({Target::m1, 100, 200U}) == Result::accepted, "setup pulse");
        check(rig.start(bad) == Result::out_of_limits && !rig.motors.output_enabled(),
              "an out-of-limit request stops everything");
    }

    check(rig.start({Target::m1, 100, 200U}) == Result::accepted &&
              rig.start({Target::s1, 1'500, 200U}) == Result::accepted &&
              !rig.motors.output_enabled() && rig.servo.running(),
          "a servo pulse stops the motor first");
    check(rig.start({Target::m4, 100, 200U}) == Result::busy && !rig.motors.output_enabled(),
          "a motor waits for the servo frame to finish");
    rig.servo.on_timer_interrupt();
    check(rig.start({Target::m4, 100, 200U}) == Result::accepted, "then it may run");
    check(rig.start({Target::none, 0, 0U}) == Result::accepted && !rig.motors.output_enabled(),
          "stop needs no duration");

    check(rig.start({Target::m4, 100, 200U}) == Result::accepted, "motor on before the stop key");
    rig.control.lock();
    check(!rig.motors.output_enabled() && pins_held_low(rig.bus), "the stop key releases the motor");
    check(rig.start({Target::m1, 100, 200U}) == Result::locked &&
              rig.start({Target::s1, 1'500, 200U}) == Result::locked && !rig.servo.running() &&
              rig.start({Target::none, 0, 0U}) == Result::accepted,
          "and nothing runs again");
}

// A host for the peer, built on the same codec.
struct Host {
    drive_bench::Key root{}, up{}, down{};
    std::array<std::uint8_t, 32U> transcript{};

    template <class Peer>
    static void deliver(Peer& peer, const r2::protocol::EncodedFrame& wire) {
        for (std::size_t i = 0U; i < wire.length; ++i) {
            peer.receive(wire.bytes[i], false);
        }
    }
    template <class Peer>
    static r2::protocol::EncodedFrame collect(Peer& peer) {
        r2::protocol::EncodedFrame wire{};
        while (peer.transmitting()) {
            wire.bytes[wire.length++] = peer.next_byte();
            peer.byte_sent();
        }
        return wire;
    }

    template <class Peer>
    bool connect(Peer& peer, const std::uint8_t nonce) {
        r2::protocol::Frame hello{};
        hello.type = r2::protocol::MessageType::hello;
        hello.sequence = 1U;
        hello.payload_length = 28U;
        hello.payload[0] = nonce;
        hello.payload[24] = 1U;
        hello.payload[25] = 1U;
        hello.payload[26] = 192U;
        r2::protocol::EncodedFrame wire{};
        if (!r2::protocol::encode_authenticated(hello, root, wire)) {
            return false;
        }
        deliver(peer, wire);
        const auto reply = collect(peer);
        r2::protocol::Frame caps{};
        if (r2::protocol::decode_authenticated(reply.bytes.data(), reply.length, root, caps) !=
                r2::protocol::DecodeStatus::ok ||
            std::memcmp(caps.payload.data(), "SNPR", 4U) != 0) {
            return false;
        }
        drive_bench::Key salt{};
        std::copy_n(caps.payload.begin() + 4, 32U, salt.begin());
        const auto prk = r2::protocol::internal::bench_hmac_full(salt, root.data(), root.size());
        up = r2::protocol::SessionHandshake::expand(prk, "R2CP-SBC-TO-MCU-V1", 18U);
        down = r2::protocol::SessionHandshake::expand(prk, "R2CP-MCU-TO-SBC-V1", 18U);
        r2::protocol::internal::Sha256Ctx context{};
        r2::protocol::internal::sha256_init(context);
        r2::protocol::internal::sha256_update(context, wire.bytes.data(), wire.length);
        r2::protocol::internal::sha256_update(context, reply.bytes.data(), reply.length);
        transcript = r2::protocol::internal::sha256_finalize(context);
        r2::protocol::Frame finish{};
        finish.type = r2::protocol::MessageType::hello;
        finish.sequence = 2U;
        finish.payload_length = 36U;
        std::memcpy(finish.payload.data(), "HFIN", 4U);
        std::copy(transcript.begin(), transcript.end(), finish.payload.begin() + 4);
        if (!r2::protocol::encode_authenticated(finish, up, wire)) {
            return false;
        }
        deliver(peer, wire);
        (void)collect(peer);
        return peer.state() == Peer::State::ready;
    }

    [[nodiscard]] r2::protocol::EncodedFrame pulse(const std::uint32_t sequence,
                                                   const std::uint8_t target, const int value,
                                                   const unsigned duration,
                                                   const drive_bench::Key& key) const {
        r2::protocol::Frame frame{};
        frame.type = r2::protocol::MessageType::motion_command;
        frame.sequence = sequence;
        frame.payload_length = 12U;
        std::memcpy(frame.payload.data(), "BPR1", 4U);
        frame.payload[4] = target;
        frame.payload[6] = static_cast<std::uint8_t>(value);
        frame.payload[7] = static_cast<std::uint8_t>(value >> 8);
        frame.payload[8] = static_cast<std::uint8_t>(duration);
        frame.payload[9] = static_cast<std::uint8_t>(duration >> 8U);
        r2::protocol::EncodedFrame wire{};
        check(r2::protocol::encode_authenticated(frame, key, wire), "encode pulse");
        return wire;
    }
};

void test_peer() {
    Rig rig;
    drive_bench::Identity identity;
    identity.device_key.fill(0x5AU);
    identity.boot = 4U;
    Host host;
    host.root = identity.device_key;
    using Peer = drive_bench::Peer<Rig>;
    Peer peer{identity, rig};

    Host::deliver(peer, host.pulse(3U, 1U, 100, 200U, host.root));
    Host::deliver(peer, host.pulse(3U, 1U, 100, 200U, host.up));
    check(!rig.motors.output_enabled(), "no motion before the handshake");
    check(host.connect(peer, 1U), "handshake completes");

    const auto good = host.pulse(3U, 1U, 100, 200U, host.up);
    Host::deliver(peer, host.pulse(3U, 1U, 100, 200U, host.root));
    Host::deliver(peer, host.pulse(3U, 1U, 100, 200U, host.down));
    check(!rig.motors.output_enabled(), "only the session key can move anything");
    Host::deliver(peer, good);
    check(rig.motors.output_enabled(), "an authenticated pulse runs");
    const auto ack = Host::collect(peer);
    r2::protocol::Frame decoded{};
    check(r2::protocol::decode_authenticated(ack.bytes.data(), ack.length, host.down, decoded) ==
                  r2::protocol::DecodeStatus::ok &&
              decoded.type == r2::protocol::MessageType::command_acknowledgement &&
              decoded.payload[4] == 3U && decoded.payload[8] == 0U,
          "it is acknowledged");
    drive_bench::Telemetry readings;
    readings.left = -2;
    readings.battery.voltage_v = 11.5F;
    readings.battery.voltage_valid = true;
    readings.imu.valid = true;
    readings.imu.angular_velocity_rad_s[0] = 50.0F;
    peer.report(readings);
    const auto report = Host::collect(peer);
    check(r2::protocol::decode_authenticated(report.bytes.data(), report.length, host.down, decoded) ==
                  r2::protocol::DecodeStatus::ok &&
              std::memcmp(decoded.payload.data(), "SNT1\xFE\xFF\xFF\xFF", 8U) == 0 &&
              decoded.payload[16] == 0xECU && decoded.payload[17] == 0x2CU &&
              decoded.payload[26] == 0xFFU && decoded.payload[27] == 0x7FU,
          "a report carries battery millivolts and saturates");
    rig.stop();
    Host::deliver(peer, good);
    check(!rig.motors.output_enabled() && !peer.transmitting(), "a replay is ignored");

    auto tampered = host.pulse(4U, 1U, 100, 200U, host.up);
    tampered.bytes[30] = static_cast<std::uint8_t>(tampered.bytes[30] ^ 0x10U);
    Host::deliver(peer, tampered);
    check(!rig.motors.output_enabled(), "a tampered pulse is ignored");

    Host::deliver(peer, host.pulse(5U, 1U, 100, 900U, host.up));
    (void)Host::collect(peer);
    check(rig.motors.output_enabled(), "motor on before reconnect");
    const auto old_key = host.up;
    check(host.connect(peer, 2U) && !rig.motors.output_enabled(), "a new handshake stops the motor");
    Host::deliver(peer, host.pulse(6U, 1U, 100, 200U, old_key));
    check(!rig.motors.output_enabled(), "the old session key is dead");

    const auto lost = host.pulse(7U, 1U, 100, 200U, host.up);
    for (std::size_t i = 0U; i < lost.length; ++i) {
        peer.receive(lost.bytes[i], i == 20U);
    }
    check(!rig.motors.output_enabled(), "a frame with lost bytes is dropped");

    identity.boot = 0U;
    Peer unprovisioned{identity, rig};
    check(!host.connect(unprovisioned, 3U), "no key or boot slot means no session");
}

}  // namespace

int main() {
    test_motor_bridge();
    test_motor_calibration();
    test_servo();
    test_encoders();
    test_battery();
    test_imu();
    test_stop_key();
    test_pulse_limits();
    test_peer();
    if (failures == 0) {
        std::puts("bench tests passed");
    }
    return failures == 0 ? 0 : 1;
}
