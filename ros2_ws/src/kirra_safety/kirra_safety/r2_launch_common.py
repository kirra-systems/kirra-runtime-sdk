"""Shared launch pieces for the R2 mapping and localization launches.

The odom->base_link TF bridge and the measured lidar mount transform, used by
both `r2_mapping.launch.py` and `r2_localization.launch.py` so the two can
never disagree about the robot's frames.
"""

from launch.actions import DeclareLaunchArgument, OpaqueFunction
from launch.substitutions import LaunchConfiguration
from launch_ros.actions import Node

LIDAR_ARGS = ('lidar_x', 'lidar_y', 'lidar_z', 'lidar_yaw')


def lidar_mount(context):
    """The base_link->laser static transform, or an error if unmeasured."""
    if LaunchConfiguration('publish_lidar_tf').perform(context).lower() != 'true':
        return []
    vals = {a: LaunchConfiguration(a).perform(context) for a in LIDAR_ARGS}
    missing = [a for a, v in vals.items() if not v]
    if missing:
        raise RuntimeError(f'measure the lidar mount and pass {missing} '
                           '(or publish_lidar_tf:=false if /tf_static has it)')
    for a, v in vals.items():
        float(v)  # a typo fails here, not as a silently wrong map
    base = LaunchConfiguration('base_frame').perform(context)
    laser = LaunchConfiguration('laser_frame').perform(context)
    return [Node(
        package='tf2_ros', executable='static_transform_publisher', name='lidar_mount_tf',
        arguments=['--x', vals['lidar_x'], '--y', vals['lidar_y'], '--z', vals['lidar_z'],
                   '--yaw', vals['lidar_yaw'], '--frame-id', base,
                   '--child-frame-id', laser])]


def common_args():
    return [
        DeclareLaunchArgument('base_frame', default_value='base_link'),
        DeclareLaunchArgument('laser_frame', default_value='laser'),
        DeclareLaunchArgument('publish_lidar_tf', default_value='true'),
        *[DeclareLaunchArgument(a, default_value='', description='metres / radians, measured')
          for a in LIDAR_ARGS],
        Node(package='kirra_safety', executable='odom_tf', name='odom_tf', output='screen',
             parameters=[{'base_frame': LaunchConfiguration('base_frame')}]),
        OpaqueFunction(function=lidar_mount),
    ]
