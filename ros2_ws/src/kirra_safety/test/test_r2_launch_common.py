"""Host tests for the R2 launch helpers, with `launch`/`launch_ros` stubbed.

The real launch libraries are only on the robot; these stubs model just what
`lidar_mount` uses, so its fail-closed rules (no guessed lidar mount) are
checked on any host.
"""
import os
import sys
import types

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), '..'))


class _Config:
    def __init__(self, name, **_):
        self.name = name

    def perform(self, context):
        return context[self.name]


class _Node:
    def __init__(self, **kw):
        self.kw = kw


def _stub(name, **attrs):
    mod = types.ModuleType(name)
    mod.__dict__.update(attrs)
    sys.modules.setdefault(name, mod)


_stub('launch')
_stub('launch.actions', DeclareLaunchArgument=lambda *a, **k: None,
      OpaqueFunction=lambda **k: None)
_stub('launch.substitutions', LaunchConfiguration=_Config)
_stub('launch_ros')
_stub('launch_ros.actions', Node=_Node)

from kirra_safety.r2_launch_common import lidar_mount  # noqa: E402

GOOD = {'publish_lidar_tf': 'true', 'base_frame': 'base_link', 'laser_frame': 'laser',
        'lidar_x': '0.10', 'lidar_y': '0', 'lidar_z': '0.15', 'lidar_yaw': '0'}


def test_measured_mount_becomes_a_static_transform():
    [node] = lidar_mount(GOOD)
    args = node.kw['arguments']
    assert args[args.index('--x') + 1] == '0.10'
    assert args[args.index('--frame-id') + 1] == 'base_link'
    assert args[args.index('--child-frame-id') + 1] == 'laser'


def test_unmeasured_mount_refuses_to_launch():
    with pytest.raises(RuntimeError, match='lidar_z'):
        lidar_mount({**GOOD, 'lidar_z': ''})


def test_a_typo_refuses_to_launch():
    with pytest.raises(ValueError):
        lidar_mount({**GOOD, 'lidar_x': '0.1O'})


def test_mount_can_come_from_tf_static_instead():
    assert lidar_mount({**GOOD, 'publish_lidar_tf': 'false', 'lidar_x': ''}) == []
