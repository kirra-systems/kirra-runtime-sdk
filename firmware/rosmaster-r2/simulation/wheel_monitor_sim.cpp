// How well safety::WheelMonitor finds a bad wheel encoder, against the real speed
// loop and simple motors. Numbers here are evidence about the logic, never about the
// robot.
//
// The motors are fitted to the July 2026 bench sweep: speed = slope * (effort -
// offset), and a wheel at rest needs its starting effort. Every load, gain, speed,
// steering angle, drive and fault below is tried. Gains that the calibration check
// refuses are left out, since the board would not arm.
//
//   r2_wheel_monitor_sim [--quick | START_ERROR [ACCELERATION JERK]]
//
// START_ERROR is how many points more effort a wheel really needs to start than its
// calibration says. ACCELERATION and JERK are the limits each command asks for; without
// them several are tried. Exit code 1 on a missed fault or a false trip.

#include "r2/application/configuration.hpp"
#include "r2/safety/wheel_monitor.hpp"

#include <algorithm>
#include <array>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <limits>
#include <vector>

namespace {

using r2::application::PlatformConfiguration;
using r2::safety::WheelMonitor;

constexpr double kDt = 0.01;
constexpr double kMetresPerCount = 0.209466 / 825.0;
constexpr int kCycles = 400;
// Each command's own limits, down to the gentlest the board accepts.
constexpr double kNone = std::numeric_limits<double>::infinity();
constexpr std::array<r2::control::RequestedLimits, 4U> kAsked{
    {{kNone, kNone}, {0.1, kNone}, {kNone, 1.0}, {0.1, 1.0}}};

struct Motor {
    double slope;   // counts per second for each point of effort
    double offset;  // points
    double start;   // points
    double lag_s;
    double speed{0.0};
    double position{0.0};
    std::int64_t count{0};

    std::int32_t turn(const double effort) {
        const double points = std::abs(effort) * 100.0;
        const bool moving = std::abs(speed) > 20.0 || points >= start;
        const double settled =
            moving && points > offset ? std::copysign(slope * (points - offset), effort) : 0.0;
        speed += (settled - speed) * kDt / lag_s;
        position += speed * kDt;
        const auto now = static_cast<std::int64_t>(std::floor(position));
        const auto delta = static_cast<std::int32_t>(now - count);
        count = now;
        return delta;
    }
};

enum class Fault { none, dead, reversed, flicker };

struct Encoder {
    Fault fault{Fault::none};
    int jitter{0};
    std::uint32_t noise{1U};
    std::int32_t read(const std::int32_t delta, const bool broken) {
        if (!broken || fault == Fault::none) {
            return delta;
        }
        if (fault == Fault::reversed) {
            return -delta;
        }
        if (fault == Fault::dead) {
            return 0;
        }
        noise = noise * 1'664'525U + 1'013'904'223U;
        const int next = static_cast<int>(noise >> 16U) % 7 - 3;  // stays within 3 counts
        const int change = next - jitter;
        jitter = next;
        return change;
    }
};

// The commanded speed at a time: steady, a reversal, stop and go, or a slow-down.
double command(const int drive, const double speed, const double time) {
    switch (drive) {
        case 1:
            return time < 1.5 ? speed : -speed;
        case 2:
            return time < 1.5 || time >= 2.2 ? speed : 0.0;
        case 3:
            return time < 1.5 ? speed : std::copysign(r2::application::kMinimumSpeedMps, speed);
        default:
            return speed;
    }
}

struct Case {
    const char* name;
    Fault left;
    Fault right;
    bool false_trip;  // a trip here is wrong
};

struct Tally {
    int runs{0};
    int wrong{0};
    double latest_s{0.0};
    double farthest_m{0.0};
    char where[96]{};
};

struct Outcome {
    double trip_s{-1.0};
    double travel_m{0.0};
};

Outcome run(const PlatformConfiguration& platform, const std::array<Motor, 2U>& motors,
            const Case& what, const double speed, const double curvature, const int drive,
            const double broken_from, const r2::control::RequestedLimits& limits) {
    r2::control::MotionController controller{
        {static_cast<double>(platform.wheelbase_m), static_cast<double>(platform.rear_track_m),
         static_cast<double>(platform.wheel_radius_m),
         static_cast<double>(platform.maximum_steering_angle_rad)},
        {static_cast<double>(platform.maximum_speed_mps),
         static_cast<double>(platform.maximum_acceleration_mps2),
         static_cast<double>(platform.maximum_deceleration_mps2),
         static_cast<double>(platform.maximum_jerk_mps3),
         static_cast<double>(platform.maximum_steering_rate_rad_s)},
        platform.wheel_gains};
    WheelMonitor monitor{{static_cast<double>(platform.left_starting_effort),
                          static_cast<double>(platform.right_starting_effort)}};
    Motor left = motors[0U];
    Motor right = motors[1U];
    Encoder left_encoder{what.left};
    Encoder right_encoder{what.right};
    std::int32_t left_counts = 0;
    std::int32_t right_counts = 0;
    double left_from = 0.0;
    double right_from = 0.0;
    for (int cycle = 0; cycle < kCycles; ++cycle) {
        const double now = cycle * kDt;
        const bool broken = now >= broken_from;
        if (!broken) {
            left_from = left.position;
            right_from = right.position;
        }
        const double asked = command(drive, speed, now);
        const auto output = controller.update({asked, asked * curvature},
                                              left_counts * kMetresPerCount / kDt,
                                              right_counts * kMetresPerCount / kDt, kDt, limits);
        left_counts = left_encoder.read(left.turn(output.left_motor_command), broken);
        right_counts = right_encoder.read(right.turn(output.right_motor_command), broken);
        if (!monitor.update({output.left_motor_command, output.left_target_mps, left_counts},
                            {output.right_motor_command, output.right_target_mps, right_counts},
                            kDt)) {
            return {now + kDt - (what.false_trip ? 0.0 : broken_from),
                    std::max(std::abs(left.position - left_from),
                             std::abs(right.position - right_from)) *
                        kMetresPerCount};
        }
    }
    return {};
}

}  // namespace

int main(const int argc, char** argv) {
    const bool quick = argc > 1 && std::strcmp(argv[1], "--quick") == 0;
    const double start_error = argc > 1 && !quick ? std::atof(argv[1]) : 0.0;
    const std::array<Case, 9U> cases{{
        {"healthy", Fault::none, Fault::none, true},
        {"left dead", Fault::dead, Fault::none, false},
        {"right dead", Fault::none, Fault::dead, false},
        {"both dead", Fault::dead, Fault::dead, false},
        {"left reversed", Fault::reversed, Fault::none, false},
        {"right reversed", Fault::none, Fault::reversed, false},
        {"both reversed", Fault::reversed, Fault::reversed, false},
        {"left flickering", Fault::flicker, Fault::none, false},
        {"right flickering", Fault::none, Fault::flicker, false},
    }};
    std::vector<r2::control::RequestedLimits> asked{kAsked.begin(), kAsked.end()};
    if (argc > 3) {
        asked = {{std::atof(argv[2]), std::atof(argv[3])}};
    }
    // Broken from the start, or while driving at 1.0 s.
    std::array<std::array<Tally, 2U>, 9U> tally{};
    int settings = 0;
    int refused = 0;
    int shown = 0;
    int number = 0;
    for (const r2::control::RequestedLimits limits : asked) {
        for (const double load : {0.0, 5.0, 10.0, 15.0, 20.0}) {
            for (const double lag : {0.05, 0.1, 0.2}) {
                for (const double p : {0.3, 0.7, 1.5, 3.0}) {
                    for (const double i : {0.5, 2.0, 5.0, 10.0}) {
                        for (const double ff : {0.0, 0.69}) {
                            for (const double acceleration : {0.3, 1.0, 2.0}) {
                                if (quick && number++ % 29 != 0) {
                                    continue;
                                }
                                const std::array<Motor, 2U> motors{
                                    {{62.6, 10.1 + load + start_error, 12.0 + load + start_error,
                                      lag},
                                     {76.3, 3.8 + load + start_error, 6.0 + load + start_error,
                                      lag}}};
                                PlatformConfiguration platform{};
                                platform.calibrated = true;
                                platform.wheelbase_m = 0.2354F;
                                platform.rear_track_m = 0.1911F;
                                platform.wheel_radius_m = 0.0333375F;
                                platform.maximum_steering_angle_rad = 0.68F;
                                platform.maximum_speed_mps = 0.5F;
                                platform.maximum_acceleration_mps2 = static_cast<float>(acceleration);
                                platform.maximum_deceleration_mps2 = static_cast<float>(acceleration);
                                platform.maximum_jerk_mps3 = static_cast<float>(acceleration * 8.0);
                                platform.maximum_steering_rate_rad_s = 3.0F;
                                platform.battery_divider_ratio = 4.03F;
                                platform.servo_minimum_us = 1'000U;
                                platform.servo_center_us = 1'500U;
                                platform.servo_maximum_us = 2'000U;
                                platform.left_encoder_counts_per_revolution = 825U;
                                platform.right_encoder_counts_per_revolution = 825U;
                                platform.wheel_gains.left = platform.wheel_gains.right = {p, i, 0.0, ff,
                                                                                          5.0};
                                platform.left_starting_effort =
                                    static_cast<float>((motors[0U].start - start_error) / 100.0);
                                platform.right_starting_effort =
                                    static_cast<float>((motors[1U].start - start_error) / 100.0);
                                ++settings;
                                if (!r2::application::detects_stagnant_wheels(platform)) {
                                    ++refused;
                                    continue;
                                }
                                for (const double speed : {0.05, 0.1, 0.2, 0.3, 0.5, -0.05, -0.2}) {
                                    for (const double curvature : {0.0, 3.43, -3.43}) {
                                        for (int drive = 0; drive < 4; ++drive) {
                                            for (std::size_t c = 0U; c < cases.size(); ++c) {
                                                for (std::size_t late = 0U; late < 2U; ++late) {
                                                    if (cases[c].false_trip && late == 1U) {
                                                        continue;
                                                    }
                                                    const Outcome outcome =
                                                        run(platform, motors, cases[c], speed,
                                                            curvature, drive, late == 0U ? 0.0 : 1.0, limits);
                                                    Tally& t = tally[c][late];
                                                    ++t.runs;
                                                    const bool tripped = outcome.trip_s >= 0.0;
                                                    if (tripped == cases[c].false_trip) {
                                                        ++t.wrong;
                                                        if (shown++ < 12) {
                                                            std::printf(
                                                                "  wrong: %s late=%zu load %.0f lag "
                                                                "%.2f P %.1f I %.1f FF %.2f A %.1f "
                                                                "speed %.2f curve %.1f drive %d asked %.2f %.1f at "
                                                                "%.2f\n",
                                                                cases[c].name, late, load, lag, p, i,
                                                                ff, acceleration, speed, curvature,
                                                                drive, limits.acceleration_mps2,
                                                                limits.jerk_mps3, outcome.trip_s);
                                                        }
                                                    }
                                                    if (tripped) {
                                                        t.latest_s = std::max(t.latest_s, outcome.trip_s);
                                                        if (outcome.travel_m > t.farthest_m) {
                                                            t.farthest_m = outcome.travel_m;
                                                            std::snprintf(
                                                                t.where, sizeof(t.where),
                                                                "load %.0f lag %.2f P %.1f I %.1f FF "
                                                                "%.2f A %.1f v %.2f k %.1f drive %d",
                                                                load, lag, p, i, ff, acceleration,
                                                                speed, curvature, drive);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    std::printf("%d calibrations, %d refused as too weak\n", settings, refused);
    int wrong = 0;
    for (std::size_t c = 0U; c < cases.size(); ++c) {
        for (std::size_t late = 0U; late < (cases[c].false_trip ? 1U : 2U); ++late) {
            const Tally& t = tally[c][late];
            wrong += t.wrong;
            std::printf("%-17s %-12s %7d runs, %s %5d, latest %.2f s, farthest %.3f m (%s)\n",
                        cases[c].name,
                        cases[c].false_trip ? "" : (late == 0U ? "at the start" : "while moving"),
                        t.runs, cases[c].false_trip ? "false trips" : "missed", t.wrong,
                        t.latest_s, t.farthest_m, t.where);
        }
    }
    return wrong == 0 && refused < settings ? 0 : 1;
}
