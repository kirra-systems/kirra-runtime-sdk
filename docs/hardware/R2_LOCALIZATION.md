# R2 localization: map the room once, then know where the robot is

The camera memory (`KIRRA_WORLD_BRINGUP.md`) and named places
(`R2_DESTINATIONS.md`) both need the robot's pose **in a map**: a
`nav_msgs/Odometry` on `/localization/odometry` whose `header.frame_id` is
the map id. This page gets the R2 there with the vendor's ROS packages
(slam_toolbox, nav2 AMCL and map_server are installed on the image) and three
small Kirra pieces. None of them can command motion.

| Piece | What it does |
| --- | --- |
| motor consumer `/odom` | Ackermann wheel odometry (`KIRRA_R2_ODOM_ENABLED=1`) |
| `odom_tf` | broadcasts `/odom` as the `odom → base_link` transform AMCL and slam_toolbox read |
| lidar mount | `base_link → laser`; the R2 image already publishes it on `/tf_static` |
| `map_pose_relay` | AMCL's `map → odom` + wheel odometry → `/localization/odometry`; silent unless AMCL is localized and sure to 0.5 m |

## 0. Wheel odometry on

Add to `/etc/kirra/robot.env`, the file the `kirra-consumer` unit reads
(NOT `kirra.env`, which is the verifier's). The scale is the measured one from
`robot/install/env.template`; odometry needs `KIRRA_DRIVE_MODE=r2_ackermann`
in the same file. With a Snapper board (`r2cp`), use
`firmware/rosmaster-r2/drivers/README.md` instead, which also needs
`KIRRA_R2_WHEELBASE_M`:

```bash
sudo grep -E "DRIVE_MODE|ODOM" /etc/kirra/robot.env   # expect r2_ackermann
sudo tee -a /etc/kirra/robot.env <<'EOF'
KIRRA_R2_ODOM_ENABLED=1
KIRRA_R2_M_PER_TICK=0.00025101
KIRRA_R2_ODOM_PERIOD_MS=50
EOF
sudo systemctl restart kirra-consumer
timeout 5 ros2 topic echo --once /odom --field header   # frame_id: odom
```

Build the package once on the robot (not with sudo):

```bash
cd ~/kirra-runtime-sdk/ros2_ws && colcon build --packages-select kirra_safety
. install/setup.bash
```

## 1. Lidar mount

```bash
ros2 topic echo --once /tf_static      # look for base_link -> laser
```

If it is there, pass `publish_lidar_tf:=false` below. If not, measure the
lidar's offset from `base_link` (on Ackermann robots usually the centre of
the rear axle; check your URDF) and
pass `lidar_x lidar_y lidar_z lidar_yaw` in metres and radians. There are no
defaults: a guessed mount bends the map, so the launch refuses to start.

## 2. Map the room (once)

```bash
ros2 launch kirra_safety r2_mapping.launch.py publish_lidar_tf:=false
```

Drive slowly through the whole room, through Kirra as usual, with loops back
past where you started. Then save:

```bash
mkdir -p ~/maps
ros2 run nav2_map_server map_saver_cli -f ~/maps/r2-lab-v1
```

That writes `r2-lab-v1.yaml` and `.pgm`. Stop the mapping launch.

## 3. Localize

Park the robot where the map started (its origin), facing the way it faced:

```bash
ros2 launch kirra_safety r2_localization.launch.py publish_lidar_tf:=false \
  map:=$HOME/maps/r2-lab-v1.yaml map_id:=r2-lab-v1 \
  initial_x:=0.0 initial_y:=0.0 initial_yaw:=0.0
```

Or leave out `initial_*` and give the pose in RViz with "2D Pose Estimate".
Check:

```bash
ros2 topic echo --once /localization/odometry --field header   # frame_id: r2-lab-v1
```

`map_pose_relay` logs its counts every 30 s. `not_localized` means AMCL has
no pose yet; `localization_uncertain` means AMCL's spread is above 0.5 m
(drive a metre or two so it can converge); `map_transform_stale` means AMCL
stopped publishing its transform.

The `map_id` must equal `"map"` in `/etc/kirra/world/sighting_config.json`
and `map_id` in the camera params; the place coordinates there are read off
`/localization/odometry` with the robot parked at each place.
