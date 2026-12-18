#!/usr/bin/env python3
"""
Localize the R2 on a saved map and publish Kirra's map-frame pose.

    ros2 launch kirra_safety r2_localization.launch.py \\
        map:=$HOME/maps/r2-lab-v1.yaml map_id:=r2-lab-v1 \\
        lidar_x:=0.10 lidar_y:=0.0 lidar_z:=0.15 lidar_yaw:=0.0 \\
        initial_x:=0.0 initial_y:=0.0 initial_yaw:=0.0

Starts odom_tf, the lidar mount transform (same args as r2_mapping), the
nav2 map_server + AMCL (+ lifecycle manager), and map_pose_relay, which
publishes /localization/odometry for the camera memory and named places.

Without initial_x/y/yaw, AMCL waits for a pose from RViz's "2D Pose
Estimate" (/initialpose); until then the relay publishes nothing, and the
consumers refuse rather than guess. Nothing here commands motion.
Runbook: docs/hardware/R2_LOCALIZATION.md
"""

import os

from launch import LaunchDescription
from launch.actions import DeclareLaunchArgument, OpaqueFunction
from launch.substitutions import LaunchConfiguration
from launch_ros.actions import Node

from kirra_safety.r2_launch_common import common_args


def localizer(context):
    map_yaml = LaunchConfiguration('map').perform(context)
    map_id = LaunchConfiguration('map_id').perform(context)
    if not map_yaml or not os.path.isfile(map_yaml):
        raise RuntimeError(f'map:= must name a saved map .yaml (got {map_yaml!r})')
    if not map_id:
        raise RuntimeError('map_id:= is required; it must equal the sighting config "map"')
    base = LaunchConfiguration('base_frame').perform(context)
    init = [LaunchConfiguration(a).perform(context)
            for a in ('initial_x', 'initial_y', 'initial_yaw')]
    amcl = {
        'base_frame_id': base,
        'odom_frame_id': 'odom',
        'global_frame_id': 'map',
        'scan_topic': '/scan',
        'robot_model_type': 'nav2_amcl::DifferentialMotionModel',
        'tf_broadcast': True,
        'transform_tolerance': 1.0,
        'update_min_d': 0.1,
        'update_min_a': 0.2,
        'laser_max_range': 8.0,
        'min_particles': 500,
        'max_particles': 2000,
    }
    if all(init):
        x, y, yaw = (float(v) for v in init)
        amcl.update({'set_initial_pose': True,
                     'initial_pose.x': x, 'initial_pose.y': y, 'initial_pose.yaw': yaw})
    elif any(init):
        raise RuntimeError('give all of initial_x, initial_y, initial_yaw, or none')
    return [
        Node(package='nav2_map_server', executable='map_server', name='map_server',
             output='screen', parameters=[{'yaml_filename': map_yaml}]),
        Node(package='nav2_amcl', executable='amcl', name='amcl', output='screen',
             parameters=[amcl]),
        Node(package='nav2_lifecycle_manager', executable='lifecycle_manager',
             name='lifecycle_manager_localization', output='screen',
             parameters=[{'autostart': True, 'node_names': ['map_server', 'amcl']}]),
        Node(package='kirra_safety', executable='map_pose_relay', name='map_pose_relay',
             output='screen',
             parameters=[{'map_id': map_id, 'base_frame': base}]),
    ]


def generate_launch_description():
    return LaunchDescription([
        DeclareLaunchArgument('map', default_value='', description='saved map .yaml'),
        DeclareLaunchArgument('map_id', default_value='',
                              description='Kirra map id, e.g. r2-lab-v1'),
        *[DeclareLaunchArgument(a, default_value='')
          for a in ('initial_x', 'initial_y', 'initial_yaw')],
        *common_args(),
        OpaqueFunction(function=localizer),
    ])
