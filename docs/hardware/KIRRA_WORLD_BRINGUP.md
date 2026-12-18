# Kirra World on the R2 — bring-up runbook

This runbook gets the robot remembering what its camera sees, so that "Mick,
where is the red cup?" is answered from memory. Run it top to bottom on the
Orin. Each step ends with a check.

```
camera ─▶ object_detect ─▶ world_sightings ─▶ inbox ─▶ world_sighting_writer ─▶ store
          (RF-DETR Nano)     (+ map pose)                                    │
Mick "where is X?" ◀── world_explain_service ◀───────────────────────────────┘
```

Nothing in this chain can move the robot. Detectors publish targets, the
recorder writes files, and Mick answers in words. Design and fail-closed
rules: `CAMERA_PERCEPTION_INTEGRATION.md` and `docs/design/WM_SCOPE.md`
(`KIRRA-WM-SIGHTING-001`).

## 0. Prerequisites

* The Kirra stack is installed (`sudo deploy/systemd/install.sh`), including Mick.
* The camera driver publishes `/camera/color/image_raw`,
  `/camera/depth/image_raw` (registered to colour) and
  `/camera/color/camera_info`. See `CAMERA_PERCEPTION_INTEGRATION.md` §Bring-up.
* **A map-localized pose.** You need a `nav_msgs/Odometry` whose
  `header.frame_id` is your map id and whose `child_frame_id` is the robot
  base frame (`base_frame`, default `base_link`).
  This is the same contract `occy_doer` uses for named destinations
  (`R2_DESTINATIONS.md` §Localization contract). Wheel odometry in `odom`
  is refused: it can't say where in the map the robot is.

  On the R2, `R2_LOCALIZATION.md` sets this up end to end (wheel odometry,
  a map, AMCL). With AMCL running, `map_pose_relay` does the last step. It
  composes AMCL's `map -> odom` transform with wheel odometry, so the pose
  stays live while the robot stands still and `/amcl_pose` goes quiet:

  ```bash
  ros2 topic echo --once /odom | grep child_frame_id   # your base frame
  ros2 run kirra_safety map_pose_relay --ros-args \
    -p map_id:=r2-lab-v1 -p base_frame:=<that frame>
  ```

  It publishes `/localization/odometry` (the example params' `pose_topic`).
  Set the same `base_frame` in the camera params, or the recorder refuses
  every pose (the relay also refuses odometry about any other frame). It publishes
  nothing until AMCL is localized and sure to within `max_position_std_m`
  (default 0.5 m), and nothing while AMCL's transform is stale. Every 30 s it
  logs counts by reason (`ok`, `not_localized`, `localization_uncertain`,
  `map_transform_stale`, ...).

## 1. Build and install

```bash
cargo build --release -p kirra-world-explain-service \
  -p kirra-world-retention-service -p kirra-world-sighting-writer
sudo deploy/systemd/install_world.sh
sudo usermod -aG kirra "$USER"        # the recorder writes into the kirra inbox; log in again
(cd ros2_ws && colcon build --packages-select kirra_safety)
. ros2_ws/install/setup.bash          # in THIS shell; again in every new shell
```

The overlay has to be sourced in the shell that runs `ros2 launch` (and
again after logging back in, e.g. for the group change), or `ros2` cannot
find `kirra_safety`.

Check: `systemctl is-active kirra-world-explain kirra-world-retention` prints
`active` twice.

## 2. Places: the sighting config

```bash
sudo cp /etc/kirra/world/sighting_config.example.json /etc/kirra/world/sighting_config.json
sudoedit /etc/kirra/world/sighting_config.json
sudo systemctl start kirra-world-sighting-writer.path
```

Set `map` to your map id and `frame` to the map's frame id (usually `map`).
For each place you want answers about ("the workbench", "the door"), drive
the robot there and read its pose from the localizer:

```bash
ros2 topic echo --once <pose_topic> | grep -A3 'position:'
```

Then write down that x/y. Sightings snap to the nearest place within
`snap_radius_m`. A thing seen far from every place is recorded as not at a
place, never at a guessed one.

## 3. The model

On a workstation (the robot doesn't need PyTorch):

```bash
pip install "rfdetr[onnx]"
python -c "from rfdetr import RFDETRNano; print(RFDETRNano().export(output_dir='rfdetr-nano'))"
sha256sum rfdetr-nano/*.onnx
scp rfdetr-nano/*.onnx r2:/tmp/rf-detr-nano.onnx
```

On the robot:

```bash
sudo install -D -m 0644 /tmp/rf-detr-nano.onnx /opt/kirra/models/rf-detr-nano.onnx
```

Then install ONNX Runtime with GPU support built for your JetPack. That's
NVIDIA's Jetson wheel, not PyPI's x86 `onnxruntime-gpu`. Also install
`python3-opencv` and `numpy`.

## 4. Camera params

```bash
sudo cp /etc/kirra/world/camera_params.example.yaml /etc/kirra/world/camera_params.yaml
sudoedit /etc/kirra/world/camera_params.yaml
```

| Key | Set it to |
|---|---|
| `model_path`, `model_sha256` | the file from step 3 and its `sha256sum` |
| `map_id`, `pose_frame` | exactly the `map` and `frame` from step 2 |
| `pose_topic` | your localized Odometry topic |
| `mount_*` | where the camera is on the robot, measured. Check with one object at a known distance |

## 5. Pre-flight

```bash
robot/kirra_doctor.py --module world
```

Every row should PASS. Each FAIL names its fix. It checks the config, the
params, that they agree on the map, the model digest, the inbox permissions
and your group, the CUDA provider, and the services.

## 6. Run it

```bash
ros2 launch kirra_safety kirra_world.launch.py          # RF-DETR: "red cup"
ros2 launch kirra_safety kirra_world.launch.py detector:=colour   # colour only: "red"
```

Put a cup in view near a place you configured, wait a few seconds, and check:

```bash
ls /var/lib/kirra/world/done/*/          # batches the writer has recorded
journalctl -u kirra-world-sighting-writer -n 5   # "lines=N recorded=M"
```

The recorder logs `sightings recorded=… dropped={…}` every minute. A dropped
reason is the thing to fix:

* `no_localized_pose` means the pose topic is silent or not in the map.
* `frame_unusable` means the depth frame was mostly invalid.

## 7. Ask

Say "Mick, where is the red cup?" Or check without voice:

```bash
curl -s -X POST http://127.0.0.1:8120/where-is/current -d '{"name":"red cup"}'
```

Mick should say "I saw the red cup at the workbench a moment ago." The curl
returns the same answer as JSON (located, at which place, recent or stale).
Something never seen is "I haven't seen …", never a guess.

## 8. Measure odometry drift (replaces the 5 % placeholder)

Sightings taken while the robot is dead-reckoning are only trusted within a
travel budget derived from the drift rate (`KIRRA-WM-SIGHTING-001`: 5 % until
measured). To measure it (a simplified UMBmark):

1. Mark a start point and heading on the floor. Drive a 2 m square back to the
   start, 5 times clockwise and 5 times counter-clockwise, on odometry only.
2. After each run, measure how far the robot ends from the mark (cm).
3. Drift rate = the larger of the CW and CCW mean errors ÷ the distance
   driven (8 m per square). For example, 24 cm ÷ 800 cm = 0.03.
4. Put it in `policy.odometry_drift_rate` in `sighting_config.json`, then
   `sudo systemctl restart kirra-world-sighting-writer.path`.

Re-measure after any change to wheels, tyres or floor surface.
