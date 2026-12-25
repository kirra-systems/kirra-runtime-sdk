#include "r2/safety/wheel_monitor.hpp"

#include <algorithm>
#include <cmath>
#include <cstdlib>

namespace r2::safety {
namespace {

[[nodiscard]] int sign_of(const double value) noexcept {
    return (value > 0.0 ? 1 : 0) - (value < 0.0 ? 1 : 0);
}

[[nodiscard]] int target_sign(const WheelCycle& now) noexcept {
    return std::abs(now.target_mps) < WheelMonitor::kMovingMps ? 0 : sign_of(now.target_mps);
}

}  // namespace

WheelMonitor::WheelMonitor(const double left_starting_effort,
                           const double right_starting_effort) noexcept
    : left_{left_starting_effort + kTripMargin}, right_{right_starting_effort + kTripMargin} {}

void WheelMonitor::reset() noexcept {
    left_ = Wheel{left_.trip_effort};
    right_ = Wheel{right_.trip_effort};
}

bool WheelMonitor::update(const WheelCycle& left, const WheelCycle& right,
                          const double dt_s) noexcept {
    bool healthy = true;
    // Every check runs on both wheels each cycle, so none masks another.
    healthy = !stagnant(left_, left, dt_s) && healthy;
    healthy = !stagnant(right_, right, dt_s) && healthy;
    healthy = !left_behind(left_, left, right.counts, dt_s) && healthy;
    healthy = !left_behind(right_, right, left.counts, dt_s) && healthy;
    healthy = !reversed(left_, left) && healthy;
    healthy = !reversed(right_, right) && healthy;
    return healthy;
}

bool WheelMonitor::stagnant(Wheel& wheel, const WheelCycle& now, const double dt_s) noexcept {
    // Signed by direction. A flickering encoder makes the effort jump about, so a
    // cycle below the trip effort takes time off again instead of starting over.
    if (std::abs(now.effort) >= wheel.trip_effort) {
        wheel.effort_s += std::copysign(dt_s, now.effort);
    } else {
        wheel.effort_s -= std::copysign(std::min(dt_s, std::abs(wheel.effort_s)), wheel.effort_s);
    }
    wheel.effort_counts += now.counts;
    if (std::abs(wheel.effort_counts) >= kProgressCounts) {
        wheel.effort_s = 0.0;
        wheel.effort_counts = 0;
    }
    return std::abs(wheel.effort_s) >= kStagnantS - 0.5 * dt_s;
}

bool WheelMonitor::left_behind(Wheel& wheel, const WheelCycle& now, const std::int32_t partner,
                               const double dt_s) noexcept {
    const int sign = target_sign(now);
    if (sign != wheel.target_sign) {
        wheel.target_sign = sign;
        wheel.still_s = 0.0;
        wheel.still_counts = 0;
        wheel.partner_counts = 0;
    }
    if (sign == 0) {
        return false;
    }
    wheel.still_s += dt_s;
    wheel.still_counts += now.counts;
    wheel.partner_counts += partner;
    if (std::abs(wheel.still_counts) >= kProgressCounts) {
        wheel.still_s = 0.0;
        wheel.still_counts = 0;
        wheel.partner_counts = 0;
    }
    return wheel.still_s >= kStartS && std::abs(wheel.partner_counts) >= kPartnerCounts;
}

bool WheelMonitor::reversed(Wheel& wheel, const WheelCycle& now) noexcept {
    const int sign = target_sign(now);
    if (sign == 0 || sign != sign_of(now.effort)) {
        wheel.reversed_counts = 0;
        return false;
    }
    wheel.reversed_counts = std::max<std::int32_t>(wheel.reversed_counts - sign * now.counts, 0);
    return wheel.reversed_counts >= kReversedCounts;
}

}  // namespace r2::safety
