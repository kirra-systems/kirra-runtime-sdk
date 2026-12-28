# Slip logger: do the wheels and the gyro agree?

`host/slip_log.py` measures what the encoder check proposed in #1592 item 7 would see on a
healthy robot. You push the R2 by hand. The script records both wheel counts and the gyro,
removes the gyro's resting offset, and reports the mismatch between the two turns. It also
saves every lidar scan on the same clock, as data for the lidar speed check, which does not
exist yet.

**Nothing is flashed and nothing can move by itself.** It uses the drive bench image
already on the board (`e8e34c7f…`). The script can send only the connection handshake: its
port refuses every other message.

## Before you start

- Plug in M1 and M4, because the wheel sensors share those plugs. Leave steering
  unplugged. Switch the robot off before touching a plug.
- Put the R2 on the floor it will drive on. Clear about 3 m by 2 m.
- On the Jetson, stop `kirra-consumer.service` and `snapper_monitor.py`.
- Start the lidar in its own terminal. Do not start mapping or localization.
- Pick a place with walls or furniture within a few metres. Nobody else should move: you,
  directly behind the robot, are the only moving thing in the scans.
- Mark a straight line of about 2 m and have a tape measure ready.
- Put `slip_log.py` and `drive_bench.py` from the same commit in one folder. `RECORD` is
  this board's provision file.

## Record

```bash
# terminal 1
source /opt/ros/humble/setup.bash      # and the workspace that has the lidar driver
export ROS_DOMAIN_ID=28
ros2 launch ydlidar_ros2_driver ydlidar_launch.py

# terminal 2, with the same source and export lines
ros2 topic echo --once /tf_static > lidar-mount.txt    # where the lidar sits
python3 slip_log.py record slip-floor1.jsonl --provision RECORD
```

It asks for five kinds of push, three times each. For each one:

1. Set the front wheels by hand, then press Enter. **Hold the robot still for 3 seconds.**
2. At `PUSH`, push it **forward** from the rear, low down, at a slow walk. Do not lift it,
   lean on it or push it sideways.
3. Stop, press Enter, and hold it still for another 3 seconds.
4. After a straight push, type the distance you measured with the tape. It is the only
   independent truth for both the wheels and the lidar.

| Push | Front wheels | Distance |
|---|---|---|
| straight | straight | at least 1.5 m |
| gentle left, gentle right | about halfway | at least 1.5 m, radius 0.45 to 3 m |
| tight left, tight right | against the stop | one full circle (about 1.8 m), radius near 0.29 m |

The steering angle need not be exact: the radius is measured. Repeat a push marked
`NOT USED`, or marked in brackets because it did not match its name. Use a new file for
each floor type.

`LIDAR NOT USABLE` means that run's scans cannot be matched to its wheel reports. The gyro
result still counts, but repeat the push. `--no-lidar` records without the lidar.

To print the result again later, on any computer: `python3 slip_log.py report FILE`.

## Read the result

The summary gives the median and worst mismatch over each 0.30 m, and how many exceed the
proposed 17 % limit. Each of those would have stopped a healthy robot.

- The check divides by the slower wheel's travel. In a tight turn, slip of the outer
  wheel therefore counts about double.
- If tight turns left and right are off by a similar amount every time, the track width
  (0.1911 m) or the counts per turn (825) may be wrong, rather than the wheels slipping.
- `WHEELS AND GYRO TURN OPPOSITE WAYS` means a sign or a plug is swapped. Stop and find out
  which before using the numbers.

**What this cannot show:** slip under motor power. Hand pushing puts no drive or braking
torque on the rear wheels, so treat the result as the least slip to expect. It has to be
measured again under power before the check's limit is set.

Keep the `.jsonl` files (a few tens of MB) and `lidar-mount.txt`. They hold every wheel
report and scan. In each scan, `at` is the driver's own scan time moved to the clock of the
wheel reports (the first number of each sample), so the two can be compared directly.
Whether the driver stamps the start or the end of a turn (about 0.1 s) is not known yet.
