"""Host tests for odom_tf_core (no ROS)."""
import math
import os
import sys

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), '..'))

from kirra_safety.odom_tf_core import odom_transform  # noqa: E402

Q90 = (0.0, 0.0, math.sin(math.pi / 4), math.cos(math.pi / 4))


def call(**kw):
    a = dict(frame_id='odom', child_frame_id='base_link', expect_frame='odom',
             expect_child='base_link', position=(1.0, 2.0, 0.3), orientation=Q90,
             stamp_ms=5)
    a.update(kw)
    return odom_transform(**a)


def test_planar_transform_from_a_good_sample():
    (t, q), why = call()
    assert why == 'ok' and t == (1.0, 2.0, 0.0)
    assert q == pytest.approx(Q90)


@pytest.mark.parametrize('kw,why', [
    ({'expect_frame': ''}, 'unconfigured'),
    ({'frame_id': 'map'}, 'wrong_frame'),
    ({'child_frame_id': 'base_footprint'}, 'wrong_child'),
    ({'stamp_ms': 0}, 'no_stamp'),
    ({'position': (math.inf, 0.0)}, 'invalid'),
    ({'orientation': (0.0, 0.0, 0.0, 0.0)}, 'invalid'),
])
def test_refuses(kw, why):
    assert call(**kw) == (None, why)
