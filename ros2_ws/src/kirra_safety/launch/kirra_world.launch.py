#!/usr/bin/env python3
"""
Kirra World camera memory: a detector + the sighting recorder, in one launch.

    robot/kirra_doctor.py --module world          # pre-flight first
    ros2 launch kirra_safety kirra_world.launch.py
    ros2 launch kirra_safety kirra_world.launch.py detector:=colour

  detector:=ml      (default) object_detect, RF-DETR Nano: "red cup", "cup"
  detector:=colour  camera_detect, the classical tier: colour terms only

Both read /etc/kirra/world/camera_params.yaml (`params_file:=` to override;
example: deploy/systemd/world-camera-params.example.yaml). The recorder's
input topic is wired here, never in the params file, so it always matches the
detector that was started. The vendor camera driver is started separately.

Nothing here publishes a command: detectors publish targets, the recorder
writes files into the Kirra World inbox. Runbook:
docs/hardware/KIRRA_WORLD_BRINGUP.md
"""

from launch import LaunchDescription
from launch.actions import DeclareLaunchArgument
from launch.conditions import IfCondition
from launch.substitutions import LaunchConfiguration, PythonExpression
from launch_ros.actions import Node

DEFAULT_PARAMS = '/etc/kirra/world/camera_params.yaml'
TOPICS = {
    'ml': '/object_detect/detections',
    'colour': '/camera_detect/detections',
}


def generate_launch_description():
    params = LaunchConfiguration('params_file')
    detector = LaunchConfiguration('detector')
    is_ml = PythonExpression(["'", detector, "' == 'ml'"])
    is_colour = PythonExpression(["'", detector, "' == 'colour'"])
    topic = PythonExpression([repr(TOPICS), ".get('", detector, "', '')"])

    return LaunchDescription([
        DeclareLaunchArgument('params_file', default_value=DEFAULT_PARAMS,
                              description='ROS 2 params for the detector and recorder'),
        DeclareLaunchArgument('detector', default_value='ml',
                              choices=sorted(TOPICS),
                              description='ml (RF-DETR nouns) or colour (classical)'),
        Node(package='kirra_safety', executable='object_detect', name='object_detect',
             parameters=[params], output='screen', condition=IfCondition(is_ml)),
        Node(package='kirra_safety', executable='camera_detect', name='camera_detect',
             parameters=[params], output='screen', condition=IfCondition(is_colour)),
        Node(package='kirra_safety', executable='world_sightings', name='world_sightings',
             parameters=[params, {'detections_topic': topic}], output='screen'),
    ])
