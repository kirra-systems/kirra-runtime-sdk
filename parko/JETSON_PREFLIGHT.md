# Parko preflight on the R2 Jetson

Record the exact Git revision, L4T release, ROS distribution and domain, model digests, map ID, and enabled gates. Use an isolated test setup with propulsion inhibited. This procedure does not authorize motion.

## 1. Check localization

Source ROS 2 Humble and the R2 overlay. Use the site's existing ROS domain. Inspect the [R2 relay](../docs/hardware/R2_LOCALIZATION.md) before starting the policy process.

```bash
ros2 topic info -v /localization/odometry
ros2 topic echo /localization/odometry --once --field header --qos-reliability best_effort
```

The relay publishes its configured map ID in the header. Verify it against the surveyed commit-zone polygons and the deployed camera and sighting configuration. Do not infer identity from the first message or relabel raw wheel odometry. For a site verified as `r2-lab-v1` the policy environment would include

```bash
export PARKO_POSE_TOPIC=/localization/odometry
export PARKO_POSE_MAP_ID=r2-lab-v1
```

No override preserves the original `map` check. Keep the pose source and commit-zone spec paired. A map mismatch must clear the anchor. Verify loss of localization and recovery with propulsion inhibited. Arrival time is still used for freshness, so check upstream capture latency separately.

## 2. Verify a real policy producer

The repository supplies the policy subscriber. A deployment must supply the model-specific stamped observation producer. Detector boxes, wheel odometry and raw image bytes are not substitutes. Use an absolute topic name and the actual model input length. From the repository root on the ROS host, with those two values set, run

```bash
python3 scripts/parko_jetson_preflight.py --elements "${POLICY_INPUT_ELEMENTS:?set model input length}"
```

The check reads `PARKO_STAMPED_SENSOR_TOPIC`. It samples 50 messages, expects a single reliable String publisher, finite vectors, increasing Unix millisecond timestamps, at most 200 ms age and at most 50 ms between observed callbacks. These are the stock node budgets. A failure calls for diagnosis before moving on. Passing is a short transport observation only. Verify the producer identity, feature ordering, units, and time synchronization separately.

## 3. Bring up perception and control separately

Build the [Jetson image](../deploy/docker/PARKO_TRT_JETSON.md) against the flashed L4T and matching GPU runtime. Start detector-only with its own model first. Check actual timestamps, encoding, model dimensions, stale-frame rejection and inference timing. Then test the policy with its own model and actuator output isolated. Confirm no other command publisher owns the actuator. Verify clearance, missing frames, emergency stops, independent watchdog and the T0–T3 stop trace before any powered motion trial. Keep missing timing evidence inconclusive.

## Phase 2 audit disposition

The redundant planner forwarding module was removed by #1550. The ten retained exceptions have distinct purposes.

| Area | Disposition |
| --- | --- |
| Schema conformance, traceability, WCET | Keep verification tooling and test-only callers. Host timing does not establish Jetson timing. |
| Lanelet2, trajectory redundancy hardening | Keep public parser and equivalence helpers. Revisit when consumers are selected. |
| Fleet transport, Cyclone DDS, nvbootctrl | Retain for separate transport and A/B rollout work. Do not activate them during bring-up. |
| Radar and PointCloud2 | Keep tested shims until the corresponding sensors and frames are specified. |
