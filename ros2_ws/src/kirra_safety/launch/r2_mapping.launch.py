#!/usr/bin/env python3
"""
Map a room with the R2: slam_toolbox on the lidar + Kirra's wheel odometry.

    ros2 launch kirra_safety r2_mapping.launch.py \\
        lidar_x:=0.10 lidar_y:=0.0 lidar_z:=0.15 lidar_yaw:=0.0
    # drive slowly around the room (through Kirra, as usual), then:
    ros2 run nav2_map_server map_saver_cli -f ~/maps/r2-lab-v1

Needs the motor consumer's wheel odometry on (KIRRA_R2_ODOM_ENABLED=1) and
/scan from the lidar unit. Starts:
  * odom_tf: /odom -> the odom->base_link transform;
  * the base_link->laser mount transform from the measured lidar_* args
    (no defaults: a guessed mount bends the map). If /tf_static already
    carries it, pass publish_lidar_tf:=false instead;
  * slam_toolbox in mapping mode.
Nothing here commands motion. Runbook: docs/hardware/R2_LOCALIZATION.md
"""

from launch import LaunchDescription
from launch.substitutions import LaunchConfiguration
from launch_ros.actions import Node

from kirra_safety.r2_launch_common import common_args


def generate_launch_description():
    return LaunchDescription([
        *common_args(),
        Node(package='slam_toolbox', executable='async_slam_toolbox_node',
             name='slam_toolbox', output='screen',
             parameters=[{
                 'mode': 'mapping',
                 'odom_frame': 'odom',
                 'map_frame': 'map',
                 'base_frame': LaunchConfiguration('base_frame'),
                 'scan_topic': '/scan',
                 'resolution': 0.05,
                 'max_laser_range': 8.0,
                 'minimum_travel_distance': 0.1,
                 'minimum_travel_heading': 0.1,
             }]),
    ])
