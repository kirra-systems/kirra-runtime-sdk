// Host-only commissioning probe. The real firmware application receives a track
// command in standby; the simulated bridge and wheel plant observe the result.
#include "host_hal.hpp"
#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstdlib>

struct Wheel {
    double speed = 0.0;
    double distance = 0.0;
    int ticks = 0;

    int sample(std::int16_t duty, double meters_per_tick) {
        speed += (1.7 * duty / 32767.0 - speed) * (0.01 / 0.08);
        distance += speed * 0.01;
        const int next = static_cast<int>(std::lround(distance / meters_per_tick));
        const int delta = next - ticks;
        ticks = next;
        return delta;
    }
};

int main(int argc, char** argv) {
    if (argc != 4) return 2;
    const bool control = std::strcmp(argv[3], "positive-control") == 0;
    const bool missing_command = std::strcmp(argv[3], "missing-command") == 0;
    if (!control && !missing_command && std::strcmp(argv[3], "inhibited") != 0) return 2;
    auto platform = app_test::calibrated_platform();
    platform.wheelbase_m = std::strtof(argv[1], nullptr);
    platform.maximum_speed_mps = std::strtof(argv[2], nullptr);
    if (!r2::application::valid_configuration(platform)) return 2;

    app_test::TestClock clock;
    app_test::TestMotors motors;
    app_test::TestSteering steering;
    app_test::TestEncoders encoders;
    app_test::TestImu imu;
    app_test::TestBattery battery;
    app_test::TestEstop estop;
    app_test::TestWatchdog watchdog;
    app_test::TestSupply supply;
    app_test::TestTransport transport;
    battery.sample_ = app_test::healthy_battery();
    imu.sample_ = app_test::healthy_imu();
    const std::array<std::uint8_t, r2::protocol::kMacKeySize> bench_key{};
    r2::application::Application app{
        {clock, motors, steering, encoders, imu, battery, estop, watchdog, transport, supply},
        app_test::make_config(platform)};
    app.initialize();
    app.begin_session(bench_key, bench_key);
    if (control) {
        // Activation needs a command first. The first cycle is 10 ms from now.
        const auto now = clock.now_us();
        transport.push(app_test::make_control_frame(bench_key, r2::protocol::MessageType::arm, 3, now));
        transport.push(app_test::make_motion_frame(bench_key, 4, now, 0.F, 0.F, 2, true));
        transport.push(app_test::make_control_frame(bench_key, r2::protocol::MessageType::activate, 5, now));
    }
    Wheel left, right;
    const double meters_per_tick = 6.283185307 * platform.wheel_radius_m /
                                   platform.left_encoder_counts_per_revolution;
    int disabled = 0, received = 0, max_ticks = 0, max_duty = 0;
    const auto window_start = clock.now_us();
    auto last_sample = window_start;
    std::uint64_t max_gap = 0, lidar_stamp = 0;
    for (unsigned step = 0; step < 100; ++step) {
        clock.advance(10000);
        // Synthetic forward range to a fixed wall, sampled at 10 Hz.
        if (step % 10 == 0 && 3.0 - (left.distance + right.distance) / 2 > 0)
            lidar_stamp = clock.now_us();
        encoders.sample_.left_delta = left.sample(motors.left_, meters_per_tick);
        encoders.sample_.right_delta = right.sample(motors.right_, meters_per_tick);
        encoders.sample_.captured_at_us = clock.now_us();
        const auto command_id = step + 6;
        if (!missing_command || step != 50) {
            transport.push(app_test::make_motion_frame(bench_key, command_id, clock.now_us(), 0.2F, 0.F, 1, true));
        }
        app.tick(0.01);
        transport.clear();
        max_gap = std::max(max_gap, clock.now_us() - last_sample);
        last_sample = clock.now_us();
        if (app.holds_command(command_id)) ++received;
        if (app.bridge_disabled() && !motors.output_enabled()) ++disabled;
        max_ticks = std::max({max_ticks, std::abs(left.ticks), std::abs(right.ticks)});
        max_duty = std::max({max_duty, std::abs(motors.left_), std::abs(motors.right_)});
    }
    std::printf("{\"now_us\":%llu,\"lidar_us\":%llu,\"encoder_us\":%llu,"
                "\"window_us\":%llu,\"max_gap_us\":%llu,\"samples\":%u,\"received\":%d,\"disabled\":%d,\"max_ticks\":%d,\"max_duty\":%d}\n",
                static_cast<unsigned long long>(clock.now_us()),
                static_cast<unsigned long long>(lidar_stamp),
                static_cast<unsigned long long>(encoders.sample_.captured_at_us),
                static_cast<unsigned long long>(last_sample - window_start),
                static_cast<unsigned long long>(max_gap), watchdog.services_, received, disabled, max_ticks, max_duty);
}
