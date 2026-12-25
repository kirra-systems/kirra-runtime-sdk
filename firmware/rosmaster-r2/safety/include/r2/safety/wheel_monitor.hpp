#pragma once

#include <cstdint>

namespace r2::safety {

// What one wheel was asked to do in a control cycle and what its encoder counted.
struct WheelCycle {
    double effort{0.0};      // applied motor command, -1 to 1
    double target_mps{0.0};  // speed asked of this wheel
    std::int32_t counts{0};
};

// The motor command (0 to 1) at which each wheel just starts to turn, loaded.
struct StartingEfforts {
    double left{0.0};
    double right{0.0};
};

// Finds a wheel encoder that is dead, flickering or reversed. A blocked wheel looks
// the same as a dead encoder and is reported too.
//
// Three checks, each on its own per wheel:
// - stagnant: kStagnantS at or above the trip effort in one direction without
//   kProgressCounts of net movement;
// - left behind: the wheel is asked to move and does not for kStartS, while the other
//   one does, whatever the effort;
// - reversed: the wheel keeps counting against both its target and its effort.
class WheelMonitor {
public:
    // Net counts that show a wheel is turning. More than an edge can flicker.
    static constexpr std::int32_t kProgressCounts = 8;
    static constexpr double kStagnantS = 0.2;
    // The effort above its starting effort at which a wheel must be turning.
    static constexpr double kTripMargin = 0.05;
    // The other wheel's counts while this one makes less than kProgressCounts. In the
    // tightest R2 turn the inner wheel still makes half the counts of the outer one.
    static constexpr std::int32_t kPartnerCounts = 64;
    // How long a wheel may take to start. The calibration must reach the trip effort
    // within kReachS, and the stagnant check needs its own time after that.
    static constexpr double kReachS = 1.0;
    static constexpr double kStartS = kReachS + kStagnantS;
    // More than a wheel coasts on after the fastest reversal.
    static constexpr std::int32_t kReversedCounts = 128;
    // A wheel asked for less than this may stand still.
    static constexpr double kMovingMps = 0.03;

    explicit WheelMonitor(const StartingEfforts& starting) noexcept;

    // Call once per control cycle. False when an encoder cannot be believed.
    [[nodiscard]] bool update(const WheelCycle& left, const WheelCycle& right,
                              double dt_s) noexcept;
    void reset() noexcept;

private:
    struct Wheel {
        double trip_effort;
        double effort_s{0.0};
        std::int32_t effort_counts{0};
        int target_sign{0};
        double still_s{0.0};
        std::int32_t still_counts{0};
        std::int32_t partner_counts{0};
        std::int32_t reversed_counts{0};
    };

    [[nodiscard]] static bool stagnant(Wheel& wheel, const WheelCycle& now, double dt_s) noexcept;
    [[nodiscard]] static bool left_behind(Wheel& wheel, std::int32_t partner,
                                          const WheelCycle& now, double dt_s) noexcept;
    [[nodiscard]] static bool reversed(Wheel& wheel, const WheelCycle& now) noexcept;

    Wheel left_;
    Wheel right_;
};

}  // namespace r2::safety
