# Parko ROS 2 control loop

The policy node (`parko_ros2_node`) drives the same frame lifecycle as the core pull loop. It retains its configured inference backend, model, governor comparator and inference deadline. The separate camera detector publishes observations only.

## Observation transport

Set `PARKO_STAMPED_SENSOR_TOPIC` to a dedicated ROS 2 topic carrying `std_msgs/msg/String`. Its data field is JSON with a capture timestamp in Unix milliseconds and the policy model's finite, nonempty observation vector. For example,

```json
{"stamp_ms":1700000000000,"data":[0.25,0.5,0.75]}
```

Supply the real capture time from a synchronized clock and the shape and units expected by the deployed model. Use a single authorized producer with strictly increasing timestamps. This transport does not authenticate producers. Do not connect the detector's box messages to this input.

An empty topic setting refuses startup. With the variable unset the original Float32MultiArray subscription remains. That type cannot carry the required capture timestamp, so it cannot authorize motion. The node never substitutes callback time for sample time.

## Timing and safety

- The configured tick period defaults to 50 ms. Supply at least one new observation per period. Only the latest sample is considered, once. Overruns skip missed periods. The clock is a Tokio timer with no hard real-time guarantee.
- Missing, malformed, duplicate, future or expired observations result in a zero twist. Freshness is checked again after inference. A closed sensor stream triggers a final stop attempt. An independent actuator watchdog is still required for transport loss or process termination.
- Warmup and recovery use at least Degraded posture. A gap breaks the recovery streak. Recovery from Degraded requires three consecutive healthy ticks by default. Governor recommendations, the source posture and the OOD monitor can only escalate restrictions. A propagated inference error latches EmergencyStop until the node is restarted.
- Clearance delivery and impact detection precede inference. Immobilization, IMU freshness, corridor containment, object RSS and scene vetoes remain on the publication path. Existing deployment requirements for object perception still apply.

## R2 deployment

Check the [Jetson preflight](JETSON_PREFLIGHT.md) for the stamped producer, matching map ID, and packaging checks. The stock R2 map relay publishes a site-specific ID on `/localization/odometry`. Pin `PARKO_POSE_MAP_ID` explicitly when using that relay.

## Verification

From `parko/`, run `cargo test -p parko-core control_loop` and `cargo test -p parko-ros2`. The ROS 2 build lanes compile the production node with ONNX and TensorRT. Before deployment, verify time synchronization, command timing, sensor disconnects, recovery and clearance on an isolated target with motion inhibited.
