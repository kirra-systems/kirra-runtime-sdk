#include "r2/application/control_loop.hpp"

#include "r2/application/configuration.hpp"
#include "r2/control/motion_controller.hpp"
#include "r2/hal/interfaces.hpp"
#include "r2/kinematics/ackermann.hpp"
#include "r2/protocol/command_ack.hpp"
#include "r2/protocol/imu_report.hpp"
#include "r2/protocol/robot_state.hpp"
#include "r2/protocol/session.hpp"
#include "r2/protocol/wire.hpp"
#include "r2/safety/safety_manager.hpp"

#include <algorithm>
#include <array>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <iterator>
#include <limits>

namespace r2::application {
namespace {

// Freshness bounds for MOTION_COMMAND.valid_for_us (docs/PROTOCOL.md: 20–1000 ms).
constexpr std::uint32_t kMinValidForUs = 20'000U;
constexpr std::uint32_t kMaxValidForUs = 1'000'000U;

constexpr double kTwoPi = 6.283185307179586;

[[nodiscard]] std::uint32_t read_u32_le(const std::uint8_t* bytes) noexcept {
    return static_cast<std::uint32_t>(bytes[0]) |
           (static_cast<std::uint32_t>(bytes[1]) << 8U) |
           (static_cast<std::uint32_t>(bytes[2]) << 16U) |
           (static_cast<std::uint32_t>(bytes[3]) << 24U);
}

[[nodiscard]] float read_f32_le(const std::uint8_t* bytes) noexcept {
    const std::uint32_t raw = read_u32_le(bytes);
    float value = 0.0F;
    std::memcpy(&value, &raw, sizeof(value));
    return value;
}

[[nodiscard]] bool usable_limit(const float limit, const float minimum) noexcept {
    return std::isfinite(limit) && (limit == 0.0F || limit >= minimum);
}

[[nodiscard]] kinematics::VehicleGeometry geometry_from(
    const PlatformConfiguration& configuration) noexcept {
    kinematics::VehicleGeometry geometry{};
    geometry.wheelbase_m = static_cast<double>(configuration.wheelbase_m);
    geometry.rear_track_m = static_cast<double>(configuration.rear_track_m);
    geometry.wheel_radius_m = static_cast<double>(configuration.wheel_radius_m);
    geometry.maximum_road_wheel_angle_rad =
        static_cast<double>(configuration.maximum_steering_angle_rad);
    return geometry;
}

[[nodiscard]] control::MotionLimits limits_from(
    const PlatformConfiguration& configuration) noexcept {
    control::MotionLimits limits{};
    limits.maximum_speed_mps = static_cast<double>(configuration.maximum_speed_mps);
    limits.maximum_acceleration_mps2 =
        static_cast<double>(configuration.maximum_acceleration_mps2);
    limits.maximum_deceleration_mps2 =
        static_cast<double>(configuration.maximum_deceleration_mps2);
    limits.maximum_jerk_mps3 = static_cast<double>(configuration.maximum_jerk_mps3);
    limits.maximum_steering_rate_rad_s =
        static_cast<double>(configuration.maximum_steering_rate_rad_s);
    return limits;
}

[[nodiscard]] std::int16_t to_duty_q15(const double command) noexcept {
    const double clamped = std::clamp(command, -1.0, 1.0);
    const double scaled = std::round(clamped * 32'767.0);
    return static_cast<std::int16_t>(scaled);
}

}  // namespace

bool decode_motion_command(const protocol::Frame& frame, MotionCommand& out) noexcept {
    if (frame.type != protocol::MessageType::motion_command) {
        return false;
    }
    if (frame.payload_length < kMotionCommandPayloadBytes) {
        return false;
    }
    const std::uint8_t* const payload = frame.payload.data();
    const std::uint8_t raw_mode = payload[24];
    if (raw_mode > static_cast<std::uint8_t>(MotionMode::hold_zero)) {
        return false;
    }
    MotionCommand decoded{};
    decoded.command_id = read_u32_le(payload + 0);
    decoded.valid_for_us = read_u32_le(payload + 4);
    decoded.velocity_mps = read_f32_le(payload + 8);
    decoded.curvature_per_m = read_f32_le(payload + 12);
    decoded.acceleration_limit_mps2 = read_f32_le(payload + 16);
    decoded.jerk_limit_mps3 = read_f32_le(payload + 20);
    decoded.mode = static_cast<MotionMode>(raw_mode);
    if (!std::isfinite(decoded.velocity_mps) ||
        !std::isfinite(decoded.curvature_per_m) ||
        !usable_limit(decoded.acceleration_limit_mps2, kMinimumAccelerationLimitMps2) ||
        !usable_limit(decoded.jerk_limit_mps3, kMinimumJerkLimitMps3)) {
        return false;
    }
    out = decoded;
    return true;
}

SafetyThresholds default_thresholds() noexcept {
    SafetyThresholds thresholds{};
    thresholds.minimum_battery_voltage_v = 10.0F;
    thresholds.maximum_battery_voltage_v = 13.0F;  // a full 3S pack is 12.6 V
    thresholds.maximum_battery_current_a = 20.0F;
    thresholds.maximum_temperature_c = 70.0F;
    thresholds.maximum_angular_rate_rad_s = 20.0F;
    thresholds.maximum_linear_acceleration_mps2 = 80.0F;
    thresholds.encoder_plausibility_factor = 1.5;
    thresholds.runaway_factor = 2.0;
    thresholds.motion_stopped_epsilon_mps = 0.02;
    thresholds.maximum_tick_s = 0.02;
    return thresholds;
}

Application::Application(const HalBundle& hal, const ApplicationConfig& config) noexcept
    : hal_(hal),
      platform_(config.platform),
      thresholds_(config.thresholds),
      controller_(geometry_from(config.platform),
                  limits_from(config.platform),
                  config.platform.wheel_gains),
      wheel_monitor_({static_cast<double>(config.platform.left_starting_effort),
                      static_cast<double>(config.platform.right_starting_effort)}),
      actuation_locked_(config.actuation_locked),
      stagnant_wheels_detectable_(detects_stagnant_wheels(config.platform)) {}

void Application::initialize() noexcept {
    safety_.begin_self_test();
    // Firmware self-consistency POST. The live configuration and sensor inputs
    // are gated on each tick by evaluate(); an invalid/uncalibrated record
    // raises configuration_invalid there and blocks arming.
    safety_.complete_self_test(true);
}

void Application::tick(const double dt_s) noexcept {
    hal_.watchdog.service();
    now_us_ = hal_.clock.now_us();

    bool link_corrupt = false;
    drain_transport(link_corrupt);

    const hal::EncoderSnapshot encoders = hal_.encoders.snapshot();
    WheelSpeeds speeds{};
    speeds.left_mps = wheel_speed_mps(
        encoders.left_delta, platform_.left_encoder_counts_per_revolution, dt_s);
    speeds.right_mps = wheel_speed_mps(
        encoders.right_delta, platform_.right_encoder_counts_per_revolution, dt_s);

    encoders_ = encoders;
    speeds_ = speeds;

    const safety::SafetyInputs inputs = build_inputs(dt_s, speeds, link_corrupt);
    safety_.evaluate(inputs);

    actuate(speeds, dt_s);
}

void Application::drain_transport(bool& link_corrupt) noexcept {
    // Bound the per-tick work: at most kMaxFramesPerTick frames are processed so
    // a flood cannot stall the control cycle. The transport delivers at most one
    // COBS-framed datagram per read() (AOU: the link layer is frame-delimited).
    constexpr std::size_t kMaxFramesPerTick = 16U;
    std::array<std::uint8_t, protocol::kMaximumEncodedFrame> buffer{};
    for (std::size_t frame_index = 0U; frame_index < kMaxFramesPerTick; ++frame_index) {
        const std::size_t length = hal_.transport.read(buffer.data(), buffer.size());
        if (length == 0U) {
            return;
        }
        if (!session_open_) {
            continue;  // nobody to trust, so nothing is even looked at
        }
        protocol::Frame frame{};
        const protocol::DecodeStatus status = protocol::decode_authenticated(
            buffer.data(), length, link_key_, frame);
        if (status != protocol::DecodeStatus::ok) {
            // A structurally corrupt frame degrades link health; an
            // authentication failure is simply dropped (fail-closed, no trust).
            if (status == protocol::DecodeStatus::crc_mismatch ||
                status == protocol::DecodeStatus::malformed_cobs ||
                status == protocol::DecodeStatus::bad_magic ||
                status == protocol::DecodeStatus::unsupported_version) {
                link_corrupt = true;
            }
            continue;
        }
        // Strictly increasing, so a recorded frame never acts twice.
        if (frame.sequence <= received_sequence_) {
            acknowledge(frame, protocol::AckResult::replay);
            continue;
        }
        received_sequence_ = frame.sequence;
        acknowledge(frame, handle_frame(frame));
    }
}

void Application::begin_session(
    const std::array<std::uint8_t, protocol::kMacKeySize>& inbound,
    const std::array<std::uint8_t, protocol::kMacKeySize>& outbound) noexcept {
    end_session();
    link_key_ = inbound;
    reply_key_ = outbound;
    received_sequence_ = protocol::kSessionFirstSequence;
    sent_sequence_ = protocol::kSessionFirstSequence;
    session_open_ = true;
}

void Application::end_session() noexcept {
    session_open_ = false;
    link_key_.fill(0U);
    reply_key_.fill(0U);
    command_valid_ = false;
    (void)safety_.disarm();
}

void Application::send(protocol::Frame& frame) noexcept {
    if (!session_open_ || sent_sequence_ == std::numeric_limits<std::uint32_t>::max()) {
        return;
    }
    frame.sequence = ++sent_sequence_;
    frame.source_time_us = now_us_;
    protocol::EncodedFrame wire{};
    if (protocol::encode_authenticated(frame, reply_key_, wire)) {
        (void)hal_.transport.write(wire.bytes.data(), wire.length);
    }
}

void Application::acknowledge(const protocol::Frame& frame,
                              const protocol::AckResult result) noexcept {
    if (!session_open_) {
        return;
    }
    protocol::CommandAck ack{};
    if (frame.type == protocol::MessageType::motion_command && frame.payload_length >= 4U) {
        ack.command_id = read_u32_le(frame.payload.data());
    }
    ack.received_sequence = frame.sequence;
    ack.applied_at_us = now_us_;
    ack.result = result;
    ack.safety_state = static_cast<std::uint8_t>(safety_.state());
    ack.active_faults = safety_.active_faults();
    protocol::Frame reply{};
    reply.type = protocol::MessageType::command_acknowledgement;
    reply.flags = 2U;
    reply.payload_length = static_cast<std::uint16_t>(protocol::kCommandAckPayloadSize);
    if (protocol::encode_command_ack(ack, reply.payload.data(), reply.payload.size())) {
        send(reply);
    }
}

void Application::send_robot_state() noexcept {
    protocol::RobotState state{};
    state.safety_state = static_cast<std::uint8_t>(safety_.state());
    state.actuation_locked = actuation_locked_;
    state.active_faults = static_cast<std::uint32_t>(safety_.active_faults());
    state.latched_faults = static_cast<std::uint32_t>(safety_.latched_faults());
    state.left_count = static_cast<std::uint32_t>(encoders_.left_count);
    state.right_count = static_cast<std::uint32_t>(encoders_.right_count);
    if (platform_.calibrated) {
        state.left_mm_s = protocol::to_milli(speeds_.left_mps);
        state.right_mm_s = protocol::to_milli(speeds_.right_mps);
        state.steering_mrad = protocol::to_milli(steering_angle_rad_);
    }
    if (battery_.voltage_valid && battery_.voltage_v >= 0.0F && battery_.voltage_v < 65.0F) {
        state.battery_mv = static_cast<std::uint16_t>(battery_.voltage_v * 1'000.0F);
    }
    if (command_valid_ && now_us_ >= last_command_us_) {
        state.command_age_ms = static_cast<std::uint16_t>(
            std::min<std::uint64_t>((now_us_ - last_command_us_) / 1'000U, 65'534U));
    }
    const auto payload = protocol::encode_robot_state(state);
    protocol::Frame frame{};
    frame.type = protocol::MessageType::robot_state;
    frame.payload_length = static_cast<std::uint16_t>(payload.size());
    std::copy(payload.begin(), payload.end(), frame.payload.begin());
    send(frame);
}

void Application::send_imu() noexcept {
    protocol::ImuReport report{};
    std::copy_n(std::begin(imu_.acceleration_mps2), 3U, report.acceleration_mps2.begin());
    std::copy_n(std::begin(imu_.angular_velocity_rad_s), 3U, report.rotation_rad_s.begin());
    report.temperature_c = imu_.temperature_c;
    report.valid = imu_.valid;
    const auto payload = protocol::encode_imu_report(report);
    protocol::Frame frame{};
    frame.type = protocol::MessageType::imu;
    frame.payload_length = static_cast<std::uint16_t>(payload.size());
    std::copy(payload.begin(), payload.end(), frame.payload.begin());
    send(frame);
}

bool Application::recent(const protocol::Frame& frame,
                         const std::uint64_t limit_us) const noexcept {
    return frame.source_time_us <= now_us_ && now_us_ - frame.source_time_us <= limit_us;
}

protocol::AckResult Application::refusal() const noexcept {
    return (safety_.active_faults() | safety_.latched_faults()) != 0U
               ? protocol::AckResult::faulted
               : protocol::AckResult::disarmed;
}

protocol::AckResult Application::accept_motion(const protocol::Frame& frame) noexcept {
    MotionCommand decoded{};
    if (!decode_motion_command(frame, decoded)) {
        return protocol::AckResult::invalid;
    }
    if (!recent(frame, command_budget_us(decoded))) {
        return protocol::AckResult::stale;
    }
    command_ = decoded;
    command_valid_ = true;
    last_command_us_ = frame.source_time_us;
    if (safety_.state() != safety::SafetyState::active) {
        return refusal();
    }
    return std::fabs(decoded.velocity_mps) > platform_.maximum_speed_mps
               ? protocol::AckResult::clamped
               : protocol::AckResult::accepted;
}

protocol::AckResult Application::handle_frame(const protocol::Frame& frame) noexcept {
    using protocol::AckResult;
    using protocol::MessageType;
    if (frame.type == MessageType::motion_command) {
        return accept_motion(frame);
    }
    if (frame.type == MessageType::disarm) {  // stopping is never too late
        return safety_.disarm() ? AckResult::accepted : refusal();
    }
    if (!recent(frame, kMaxValidForUs)) {
        return AckResult::stale;
    }
    if (frame.type == MessageType::arm) {
        return safety_.arm() ? AckResult::accepted : refusal();
    }
    if (frame.type == MessageType::activate) {
        // Without a fresh command the next evaluate() would stop again at once.
        if (!command_fresh()) {
            return AckResult::disarmed;
        }
        return safety_.activate() ? AckResult::accepted : refusal();
    }
    // ACKNOWLEDGE_FAULT is intentionally NOT honored here: a network packet
    // is never physical acknowledgement (docs/PROTOCOL.md). Clearing a
    // latched fault additionally requires a separately-wired local
    // acknowledgement input, which this portable slice does not model.
    return AckResult::invalid;
}

// Motors starting up pull the pack down briefly. Averaging over about 0.3 s keeps
// such a dip from stopping the vehicle; an invalid sample is passed on at once.
hal::BatterySample Application::averaged_battery() noexcept {
    constexpr float kSampleWeight = 1.0F / 32.0F;  // at 100 Hz
    hal::BatterySample sample = hal_.battery.sample();
    if (!sample.voltage_valid || !std::isfinite(sample.voltage_v)) {
        battery_seen_ = false;
    } else if (!battery_seen_) {
        battery_seen_ = true;
    } else {
        sample.voltage_v =
            battery_.voltage_v + (sample.voltage_v - battery_.voltage_v) * kSampleWeight;
    }
    battery_ = sample;
    return sample;
}

safety::SafetyInputs Application::build_inputs(const double dt_s,
                                              const WheelSpeeds& speeds,
                                              const bool link_corrupt) noexcept {
    const double left_mps = speeds.left_mps;
    const double right_mps = speeds.right_mps;
    const hal::BatterySample battery = averaged_battery();
    const hal::ImuSample imu = hal_.imu.sample();
    imu_ = imu;

    const bool battery_voltage_safe =
        battery.voltage_valid && std::isfinite(battery.voltage_v) &&
        battery.voltage_v >= thresholds_.minimum_battery_voltage_v &&
        battery.voltage_v <= thresholds_.maximum_battery_voltage_v;
    // An absent current channel cannot indict the battery (the SBC only reports
    // current where the hardware proves that channel).
    const bool battery_current_safe =
        !battery.current_valid ||
        (std::isfinite(battery.current_a) &&
         std::fabs(battery.current_a) <= thresholds_.maximum_battery_current_a);
    const bool battery_thermal_safe =
        !battery.temperature_valid ||
        (std::isfinite(battery.temperature_c) &&
         battery.temperature_c <= thresholds_.maximum_temperature_c);
    const bool imu_thermal_safe =
        !imu.valid ||
        (std::isfinite(imu.temperature_c) &&
         imu.temperature_c <= thresholds_.maximum_temperature_c);

    bool imu_finite = true;
    bool imu_in_bounds = true;
    for (std::size_t axis = 0U; axis < 3U; ++axis) {
        const float rate = imu.angular_velocity_rad_s[axis];
        const float accel = imu.acceleration_mps2[axis];
        imu_finite = imu_finite && std::isfinite(rate) && std::isfinite(accel);
        imu_in_bounds = imu_in_bounds &&
                        std::fabs(rate) <= thresholds_.maximum_angular_rate_rad_s &&
                        std::fabs(accel) <= thresholds_.maximum_linear_acceleration_mps2;
    }

    const double max_speed = static_cast<double>(platform_.maximum_speed_mps);
    const double plausible_limit = max_speed * thresholds_.encoder_plausibility_factor;
    const double runaway_limit = max_speed * thresholds_.runaway_factor;

    // These counts were made under the output of the previous cycle.
    constexpr double kFullDuty = 32'767.0;
    const bool wheels_turn = wheel_monitor_.update(
        {last_left_duty_q15_ / kFullDuty, left_target_mps_, encoders_.left_delta},
        {last_right_duty_q15_ / kFullDuty, right_target_mps_, encoders_.right_delta}, dt_s);

    safety::SafetyInputs inputs{};
    inputs.emergency_stop_asserted = hal_.emergency_stop.asserted();
    inputs.command_fresh = command_fresh();
    inputs.battery_voltage_safe = battery_voltage_safe;
    inputs.battery_current_safe = battery_current_safe;
    inputs.thermal_safe = battery_thermal_safe && imu_thermal_safe;
    inputs.encoder_plausible = std::isfinite(left_mps) && std::isfinite(right_mps) &&
                               std::fabs(left_mps) <= plausible_limit &&
                               std::fabs(right_mps) <= plausible_limit && wheels_turn;
    // No steering-position feedback seam exists yet; a real potentiometer/encoder
    // would populate this. Absent the sensor there is nothing to contradict, so
    // it reports plausible (the commanded angle is already envelope-bounded).
    inputs.steering_plausible = true;
    inputs.imu_sane = imu.valid && imu_finite && imu_in_bounds;
    inputs.motor_runaway =
        std::fabs(left_mps) > runaway_limit || std::fabs(right_mps) > runaway_limit;
    inputs.control_deadline_met = dt_s > 0.0 && dt_s <= thresholds_.maximum_tick_s;
    inputs.communication_healthy = !link_corrupt;
    inputs.supply_stable = hal_.supply.stable();
    inputs.watchdog_healthy = hal_.watchdog.healthy();
    inputs.motion_stopped =
        std::fabs(left_mps) <= thresholds_.motion_stopped_epsilon_mps &&
        std::fabs(right_mps) <= thresholds_.motion_stopped_epsilon_mps;
    inputs.configuration_valid =
        valid_configuration(platform_) && platform_.calibrated && stagnant_wheels_detectable_;
    return inputs;
}

void Application::actuate(const WheelSpeeds& speeds, const double dt_s) noexcept {
    if (safety_.bridge_must_be_disabled()) {
        disable_actuators();
        return;
    }

    kinematics::BodyCommand requested{};
    requested.longitudinal_velocity_mps = 0.0;
    requested.yaw_rate_rad_s = 0.0;
    control::RequestedLimits limits{};
    if (safety_.motion_permitted() && command_fresh() &&
        command_.mode == MotionMode::track) {
        const double asked = static_cast<double>(command_.velocity_mps);
        const double velocity = std::fabs(asked) < kMinimumSpeedMps ? 0.0 : asked;
        const double curvature = static_cast<double>(command_.curvature_per_m);
        requested.longitudinal_velocity_mps = velocity;
        requested.yaw_rate_rad_s = velocity * curvature;
        if (command_.acceleration_limit_mps2 > 0.0F) {
            limits.acceleration_mps2 = static_cast<double>(command_.acceleration_limit_mps2);
        }
        if (command_.jerk_limit_mps3 > 0.0F) {
            limits.jerk_mps3 = static_cast<double>(command_.jerk_limit_mps3);
        }
    }
    // Every other reachable state (armed hold, controlled-stop deceleration,
    // STOP/HOLD_ZERO, or a stale command) drives the requested body command to
    // zero so the jerk-limited controller decelerates to rest under speed
    // control, on the steering angle it had. Only a fresh TRACK command brings limits
    // of its own, so none of those stops can be softened.
    const control::MotionOutput output =
        controller_.update(requested, speeds.left_mps, speeds.right_mps, dt_s, limits);
    apply_output(output);
    bridge_disabled_ = false;
}

void Application::disable_actuators() noexcept {
    hal_.motors.disable();
    hal_.steering.disable();
    controller_.reset();
    wheel_monitor_.reset();
    left_target_mps_ = 0.0;
    right_target_mps_ = 0.0;
    last_left_duty_q15_ = 0;
    last_right_duty_q15_ = 0;
    last_steering_pulse_us_ = platform_.servo_center_us;
    steering_angle_rad_ = 0.0;
    bridge_disabled_ = true;
}

void Application::apply_output(const control::MotionOutput& output) noexcept {
    const std::int16_t left_duty = to_duty_q15(output.left_motor_command);
    const std::int16_t right_duty = to_duty_q15(output.right_motor_command);
    hal_.motors.set_duty_q15(left_duty, right_duty);
    const std::uint16_t pulse = steering_pulse_us(output.steering_angle_rad);
    hal_.steering.set_pulse_us(pulse);
    last_left_duty_q15_ = left_duty;
    last_right_duty_q15_ = right_duty;
    last_steering_pulse_us_ = pulse;
    steering_angle_rad_ = output.steering_angle_rad;
    left_target_mps_ = output.left_target_mps;
    right_target_mps_ = output.right_target_mps;
}

double Application::wheel_speed_mps(const std::int32_t delta_counts,
                                    const std::uint32_t counts_per_rev,
                                    const double dt_s) const noexcept {
    if (counts_per_rev == 0U || dt_s <= 0.0) {
        return 0.0;
    }
    const double revolutions =
        static_cast<double>(delta_counts) / static_cast<double>(counts_per_rev);
    const double distance =
        revolutions * kTwoPi * static_cast<double>(platform_.wheel_radius_m);
    return distance / dt_s;
}

std::uint16_t Application::steering_pulse_us(const double angle_rad) const noexcept {
    const double center = static_cast<double>(platform_.servo_center_us);
    const double minimum = static_cast<double>(platform_.servo_minimum_us);
    const double maximum = static_cast<double>(platform_.servo_maximum_us);
    const double max_angle = static_cast<double>(platform_.maximum_steering_angle_rad);
    if (!(max_angle > 0.0) || !(minimum <= center && center <= maximum)) {
        // Degenerate servo calibration: hold the center pulse (fail-safe).
        return platform_.servo_center_us;
    }
    const double bounded = std::clamp(angle_rad, -max_angle, max_angle);
    const double fraction =
        (platform_.servo_left_is_shorter ? -bounded : bounded) / max_angle;
    const double half_span = fraction >= 0.0 ? (maximum - center) : (center - minimum);
    const double pulse = std::clamp(center + fraction * half_span, minimum, maximum);
    return static_cast<std::uint16_t>(std::lround(pulse));
}

bool Application::command_fresh() const noexcept {
    if (!command_valid_) {
        return false;
    }
    const std::uint64_t age =
        now_us_ >= last_command_us_ ? now_us_ - last_command_us_ : 0ULL;
    return age <= command_budget_us(command_);
}

std::uint64_t Application::command_budget_us(const MotionCommand& command) const noexcept {
    const std::uint64_t bounded_valid =
        std::clamp(command.valid_for_us, kMinValidForUs, kMaxValidForUs);
    return std::min<std::uint64_t>(
        static_cast<std::uint64_t>(platform_.command_timeout_ms) * 1'000U, bounded_valid);
}

safety::SafetyState Application::safety_state() const noexcept {
    return safety_.state();
}

std::uint64_t Application::active_faults() const noexcept {
    return safety_.active_faults();
}

std::uint64_t Application::latched_faults() const noexcept {
    return safety_.latched_faults();
}

bool Application::bridge_disabled() const noexcept {
    return bridge_disabled_;
}

std::int16_t Application::last_left_duty_q15() const noexcept {
    return last_left_duty_q15_;
}

std::int16_t Application::last_right_duty_q15() const noexcept {
    return last_right_duty_q15_;
}

std::uint16_t Application::last_steering_pulse_us() const noexcept {
    return last_steering_pulse_us_;
}

bool Application::command_held() const noexcept {
    return command_valid_;
}

}  // namespace r2::application
