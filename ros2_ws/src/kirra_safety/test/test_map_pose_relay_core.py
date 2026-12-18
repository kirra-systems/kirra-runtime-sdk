"""Host tests for map_pose_relay_core (no ROS)."""
import math
import os
import sys

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), '..'))

from kirra_safety.map_pose_relay_core import (  # noqa: E402
    Pose2D,
    RelayConfig,
    compose,
    pose_from_parts,
    UNKNOWN_AXIS_VARIANCE,
    all_finite,
    map_pose_covariance,
    position_std_m,
    twist_ok,
    quaternion_from_yaw,
    relay,
    yaw_from_quaternion,
)
from kirra_safety.world_sightings_core import pose_from_odometry  # noqa: E402

CFG = RelayConfig(map_id='r2-lab-v1', odom_frame='odom', base_frame='base_footprint')
ODOM = Pose2D(1.0, 0.0, 0.0)
SHIFT = Pose2D(2.0, 3.0, math.pi / 2)  # map->odom: translate, then turn left 90°


def cov(sx, sy):
    c = [0.0] * 36
    c[0], c[7] = sx * sx, sy * sy
    return c


def ok(**kw):
    args = dict(odom_frame_id='odom', odom_child_frame_id='base_footprint',
                odom_pose=ODOM, odom_stamp_ms=10_000, map_T_odom=SHIFT,
                tf_stamp_ms=10_000, amcl_std_m=0.1)
    args.update(kw)
    return relay(CFG, **args)


def test_composes_the_map_correction_with_odometry():
    pose, why = ok()
    assert why == 'ok'
    # 1 m forward in odom = 1 m along +y in the map once turned 90°.
    assert pose.x == pytest.approx(2.0) and pose.y == pytest.approx(4.0)
    assert pose.yaw == pytest.approx(math.pi / 2)


def test_compose_identity_and_wraps_yaw():
    assert compose(Pose2D(0, 0, 0), ODOM) == ODOM
    p = compose(Pose2D(0, 0, 3.0), Pose2D(0, 0, 3.0))
    assert -math.pi <= p.yaw <= math.pi and p.yaw == pytest.approx(6.0 - 2 * math.pi)


def test_quaternion_round_trip():
    for yaw in (-3.0, -1.0, 0.0, 0.5, 3.1):
        assert yaw_from_quaternion(*quaternion_from_yaw(yaw)) == pytest.approx(yaw)


@pytest.mark.parametrize('kw,why', [
    ({'odom_frame_id': 'map'}, 'odom_wrong_frame'),
    ({'odom_child_frame_id': 'base_link'}, 'odom_wrong_child'),
    ({'odom_pose': None}, 'odom_invalid'),
    ({'odom_stamp_ms': 0}, 'odom_no_stamp'),
    ({'map_T_odom': None}, 'no_map_transform'),
    ({'tf_stamp_ms': None}, 'no_map_transform'),
    ({'tf_stamp_ms': 10_000 - 501}, 'map_transform_stale'),
    ({'tf_stamp_ms': 10_000 + 2_001}, 'map_transform_from_the_future'),
    ({'amcl_std_m': None}, 'not_localized'),
    ({'amcl_std_m': 0.51}, 'localization_uncertain'),
])
def test_fails_closed(kw, why):
    assert ok(**kw) == (None, why)


def test_amcl_forward_dated_transform_is_normal():
    # AMCL stamps map->odom ahead by transform_tolerance (~1 s by default).
    assert ok(tf_stamp_ms=11_000)[1] == 'ok'
    assert ok(tf_stamp_ms=9_500)[1] == 'ok'


def test_pose_from_parts_rejects_bad_numbers():
    assert pose_from_parts((1.0, 2.0, 0.0), (0, 0, 0, 1)) == Pose2D(1.0, 2.0, 0.0)
    assert pose_from_parts((math.nan, 0.0), (0, 0, 0, 1)) is None
    assert pose_from_parts((0.0, 0.0), (0, 0, 0, 2)) is None
    assert pose_from_parts((0.0,), (0, 0, 0, 1)) is None


def test_position_std_takes_the_worse_axis():
    assert position_std_m(cov(0.1, 0.3)) == pytest.approx(0.3)
    assert position_std_m([0.0] * 35) is None
    bad = cov(0.1, 0.1)
    bad[0] = math.inf
    assert position_std_m(bad) is None
    bad[0] = -1.0
    assert position_std_m(bad) is None


def test_config_problems():
    assert CFG.problems() == []
    assert RelayConfig(map_id='').problems()
    assert RelayConfig(map_id='m', max_tf_age_ms=0).problems()
    assert RelayConfig(map_id='m', max_tf_lead_ms=True).problems()
    assert RelayConfig(map_id='m', max_position_std_m=math.nan).problems()


def test_output_meets_the_recorders_pose_contract():
    # What the node publishes (frame = map id, child = base, yaw quaternion)
    # must be accepted by world_sightings, or the relay is useless.
    pose, _ = ok()
    got = pose_from_odometry(CFG.map_id, CFG.base_frame, CFG.map_id, CFG.base_frame,
                             (pose.x, pose.y), quaternion_from_yaw(pose.yaw), 10_000)
    assert got is not None and got.x_m == pytest.approx(pose.x)
    assert got.heading_rad == pytest.approx(pose.yaw)


def test_twist_must_be_finite_throughout():
    ok_cov = [0.0] * 36
    assert twist_ok((0.2, 0.0, 0.0), (0.0, 0.0, 0.1), ok_cov)
    assert not twist_ok((math.nan, 0.0, 0.0), (0.0, 0.0, 0.1), ok_cov)
    assert not twist_ok((0.2, 0.0, 0.0), (0.0, 0.0, math.inf), ok_cov)
    bad_cov = list(ok_cov)
    bad_cov[35] = math.nan
    assert not twist_ok((0.2, 0.0, 0.0), (0.0, 0.0, 0.1), bad_cov)
    assert not twist_ok((0.2, 0.0), (0.0, 0.0, 0.1), ok_cov)
    assert not all_finite([True])


def test_published_covariance_is_amcls_planar_block():
    amcl = [0.0] * 36
    amcl[0], amcl[7], amcl[35] = 0.04, 0.09, 0.01  # x, y, yaw variances
    amcl[1] = amcl[6] = 0.02                         # x-y correlation
    amcl[5] = amcl[30] = 0.003                       # x-yaw correlation
    amcl[14] = 7.0                                   # z: AMCL's value is not ours
    out = map_pose_covariance(amcl)
    assert out[0] == 0.04 and out[7] == 0.09 and out[35] == 0.01
    assert out[1] == out[6] == 0.02 and out[5] == out[30] == 0.003
    for i in (2, 3, 4):  # z, roll, pitch: unknown, never "exactly zero"
        assert out[i * 6 + i] == UNKNOWN_AXIS_VARIANCE
    assert any(out)  # never the all-zero default


def test_published_covariance_refuses_bad_amcl_reports():
    good = [0.0] * 36
    assert map_pose_covariance(good[:35]) is None
    for idx in (0, 7, 35):
        bad = list(good)
        bad[idx] = -0.1
        assert map_pose_covariance(bad) is None
    bad = list(good)
    bad[14] = math.nan  # even an axis we discard must be a real number
    assert map_pose_covariance(bad) is None
