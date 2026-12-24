// Host tests for the bench drivers, pulse limits and the drive bench peer.

#include "peer.hpp"
#include "pulse_control.hpp"

#include "r2/drivers/encoders.hpp"
#include "r2/drivers/motor_bridge.hpp"
#include "r2/drivers/servo.hpp"

#include <array>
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
         {drive_bench::Pulse{Target::m1, 251, 200U}, drive_bench::Pulse{Target::m4, -251, 200U},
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
            std::memcmp(caps.payload.data(), "LAB4", 4U) != 0) {
            return false;
        }
        drive_bench::Key salt{};
        std::copy_n(caps.payload.begin() + 4, 32U, salt.begin());
        const auto prk = r2::protocol::internal::bench_hmac_full(salt, root.data(), root.size());
        up = drive_bench::expand(prk, "R2CP-SBC-TO-MCU-V1", 18U);
        down = drive_bench::expand(prk, "R2CP-MCU-TO-SBC-V1", 18U);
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
    test_servo();
    test_encoders();
    test_pulse_limits();
    test_peer();
    if (failures == 0) {
        std::puts("bench tests passed");
    }
    return failures == 0 ? 0 : 1;
}
