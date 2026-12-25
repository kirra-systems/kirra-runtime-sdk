// A software Snapper on a pseudo-terminal: the real link, Application and safety
// manager with healthy simulated sensors. Host tools connect to the path it prints
// first. Linux only; for tests, never evidence about the board.
//
//   snapper_board KEY_HEX DIGEST_HEX [--uncalibrated]
//
// Each change of state prints "state N left L right R". The key and digest are the
// caller's test fixtures. A line "stop" on stdin presses the stop key.

#include "host_hal.hpp"
#include "link.hpp"

#include "r2/application/runner.hpp"

#include <fcntl.h>
#include <poll.h>
#include <stdlib.h>
#include <termios.h>
#include <unistd.h>

#include <array>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <thread>

namespace {

struct SteadyClock final : r2::hal::MonotonicClock {
    std::chrono::steady_clock::time_point start{std::chrono::steady_clock::now()};
    [[nodiscard]] std::uint64_t now_us() const noexcept override {
        return static_cast<std::uint64_t>(std::chrono::duration_cast<std::chrono::microseconds>(
                                              std::chrono::steady_clock::now() - start)
                                              .count());
    }
};

// A wheel that follows its duty with a 0.1 s lag. Full duty is 2 m/s, which is 64
// counts a cycle for calibrated_platform().
struct Wheel {
    double counts_per_cycle{0.0};
    double position{0.0};
    void turn(const std::int16_t duty, std::int64_t& count, std::int32_t& delta) noexcept {
        counts_per_cycle += 0.1 * (duty * 64.0 / 32'767.0 - counts_per_cycle);
        position += counts_per_cycle;
        const auto now = static_cast<std::int64_t>(position);
        delta = static_cast<std::int32_t>(now - count);
        count = now;
    }
};

struct PtyPort {
    int fd;
    [[nodiscard]] bool read(std::uint8_t& byte, bool& gap) const noexcept {
        gap = false;
        return ::read(fd, &byte, 1U) == 1;
    }
    [[nodiscard]] bool write(const std::uint8_t* data, const std::size_t length) const noexcept {
        return ::write(fd, data, length) == static_cast<ssize_t>(length);
    }
};

bool parse_hex(const char* text, std::array<std::uint8_t, 32U>& out) {
    if (std::strlen(text) != 64U) {
        return false;
    }
    for (std::size_t i = 0U; i < out.size(); ++i) {
        unsigned value = 0U;
        if (std::sscanf(text + 2U * i, "%2x", &value) != 1) {
            return false;
        }
        out[i] = static_cast<std::uint8_t>(value);
    }
    return true;
}

}  // namespace

int main(const int argc, char** argv) {
    r2::protocol::SessionIdentity identity;
    if (argc < 3 || !parse_hex(argv[1], identity.device_key) ||
        !parse_hex(argv[2], identity.image_digest)) {
        std::fprintf(stderr, "usage: snapper_board KEY_HEX DIGEST_HEX [--uncalibrated]\n");
        return 2;
    }
    const bool calibrated = argc < 4 || std::strcmp(argv[3], "--uncalibrated") != 0;
    identity.boot = 7U;
    identity.version = 0x0001'0203U;

    const int fd = ::posix_openpt(O_RDWR | O_NOCTTY | O_NONBLOCK);
    if (fd < 0 || ::grantpt(fd) != 0 || ::unlockpt(fd) != 0) {
        return 1;
    }
    const char* const path = ::ptsname(fd);
    // Raw, and held open so a host that disconnects does not end the pair.
    const int peer = ::open(path, O_RDWR | O_NOCTTY);
    termios attributes{};
    if (peer < 0 || ::tcgetattr(peer, &attributes) != 0) {
        return 1;
    }
    ::cfmakeraw(&attributes);
    (void)::tcsetattr(peer, TCSANOW, &attributes);
    std::printf("%s\n", path);
    std::fflush(stdout);

    SteadyClock clock;
    app_test::TestMotors motors;
    app_test::TestSteering steering;
    app_test::TestEncoders encoders;
    app_test::TestImu imu;
    app_test::TestBattery battery;
    app_test::TestEstop stop;
    app_test::TestWatchdog watchdog;
    battery.sample_ = app_test::healthy_battery();
    imu.sample_ = app_test::healthy_imu();
    PtyPort port{fd};
    snapper::Link<PtyPort> link{port, identity};
    auto config = app_test::make_config(calibrated ? app_test::calibrated_platform()
                                                   : r2::application::factory_defaults(),
                                        {});
    // A shared build machine is not a control loop; do not fault on its pauses.
    config.thresholds.maximum_tick_s = 5.0;
    config.actuation_locked = !calibrated;
    r2::application::Application app{
        {clock, motors, steering, encoders, imu, battery, stop, watchdog, link}, config};
    app.initialize();

    Wheel left_wheel;
    Wheel right_wheel;
    r2::application::RunnerState runner;
    auto last_state = r2::safety::SafetyState::boot;
    bool last_driving = false;
    for (std::uint32_t cycle = 0U;; ++cycle) {
        pollfd input{STDIN_FILENO, POLLIN, 0};
        if (::poll(&input, 1U, 0) > 0) {
            char line[16]{};
            const auto got = ::read(STDIN_FILENO, line, sizeof(line) - 1U);
            if (got <= 0) {
                return 0;  // the test ended
            }
            stop.asserted_ = stop.asserted_ || std::strncmp(line, "stop", 4U) == 0;
        }
        link.poll(app);
        r2::application::run_cycle(app, clock, runner, 0.01);
        if (cycle % 10U == 0U) {
            app.send_robot_state();
        }
        if (cycle % 2U == 1U) {
            app.send_imu();
        }
        left_wheel.turn(motors.left_, encoders.sample_.left_count, encoders.sample_.left_delta);
        right_wheel.turn(motors.right_, encoders.sample_.right_count,
                         encoders.sample_.right_delta);
        const bool driving = motors.left_ != 0 || motors.right_ != 0;
        if (app.safety_state() != last_state || driving != last_driving) {
            last_state = app.safety_state();
            last_driving = driving;
            std::printf("state %u left %d right %d\n", static_cast<unsigned>(last_state),
                        motors.left_, motors.right_);
            std::fflush(stdout);
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(10));
    }
}
