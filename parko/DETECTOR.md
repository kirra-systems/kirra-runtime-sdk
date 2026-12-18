# Parko perception node

Run the detector in its own process, separate from the motion policy. Source ROS 2 and configure the ONNX Runtime shared library as for the Parko ONNX backend. From `parko/`, with a matching model and a deployment-specific freshness budget, an example launch is

```sh
PARKO_BACKEND=onnx PARKO_MODEL_PATH=/models/detector.onnx PARKO_DETECTOR_MAX_AGE_MS=100 \
  cargo run --release -p parko-ros2 --features ros2,onnx-backend --bin parko_detector_node
```

For Jetson use `tensorrt-backend` and `PARKO_BACKEND=tensorrt`. TensorRT takes precedence when both features are enabled. The process binds one model path at startup. The existing model allowlist and platform checks apply. Mock-only builds refuse startup.

## ROS 2 camera input

Set all three variables below before launching the detector to replace the JSON input with a `sensor_msgs/msg/Image` subscription. Leave `PARKO_CAMERA_TOPIC` unset to keep the original JSON path. A blank topic, missing encoding or invalid layout fails startup.

```sh
export PARKO_CAMERA_TOPIC=/camera/color/image_raw
export PARKO_CAMERA_ENCODING=bgr8
export PARKO_CAMERA_LAYOUT=nchw
```

Choose the actual wire encoding (`rgb8`, `bgr8` or `mono8`) and the deployed model layout (`nchw` or `nhwc`). Camera mode supports a single fixed batch-one tensor with three RGB channels or one grayscale channel. It strips row padding, converts BGR to RGB, resizes by nearest neighbor to the model dimensions and scales bytes to [0,1]. Use the JSON path for other preprocessing. Boxes remain in model coordinates.

The subscription uses sensor-data QoS with depth one. Use synchronized Unix capture time in `header.stamp`. Zero, invalid, future and expired timestamps are rejected at millisecond resolution. The age check runs before conversion, before inference and after inference. Camera output uses a process-local numeric `frame_id`, capture `stamp_ms` and the original ROS `source_frame`. Invalid frames produce no detection message.

## Odometry in the control node

`parko_ros2_node` uses its existing `PARKO_POSE_TOPIC` subscription to `nav_msgs/msg/Odometry` for the commit-zone map anchor. The default expected frame is `map`. For R2, pin `PARKO_POSE_MAP_ID` to the exact ID emitted by `map_pose_relay` for the surveyed commit-zone map. The subscriber accepts best-effort sensor QoS and retains only the latest pose. An ordinary `odom` frame needs an upstream transform. The node uses only finite planar position and preserves the existing arrival-time freshness budget. Producer latency remains the localization system's responsibility. A wrong frame, invalid planar position or closed stream clears the anchor. An armed commit-zone gate treats missing or expired anchors as unknown and stops. Camera detections do not feed the motion policy.

## JSON wire contract

Both topics carry `std_msgs/msg/String` with JSON. The input topic is `/parko/detector/input`. Provide a numeric frame ID, Unix milliseconds from a synchronized clock and a flat array of finite floats in the model's input order. For a three-element input, send

```json
{"frame_id":7,"stamp_ms":1700000000000,"data":[0.2,0.6,0.1]}
```

Replace the example timestamp at capture. The sensor adapter owns preprocessing. Use one fixed-shape input and a fixed `detections` output shaped `[N,6]` or `[1,N,6]` with 1–1024 rows. Each row contains center x, center y, width, height, confidence and integer class ID. Use zero-confidence padding. Default confidence cutoff is 0.5 and class-aware IoU suppression uses 0.45.

The output topic `/parko/detector/detections` echoes the frame ID and timestamp with a `detections` array. Each detection contains `class_id`, `confidence` and `bbox` in the original model coordinates. Only a successful inference can publish an empty list. Bad, future or expired samples and inference errors produce no observation. Consumers must enforce their own freshness limits. These boxes have no calibrated depth or world position and must not be used directly for clearance or motion.

## Tests

Run `cargo test -p parko-ros2 perception::tests`. With ORT installed and `ORT_DYLIB_PATH` set, run `PARKO_ONNX_REQUIRE_ORT=1 cargo test -p parko-ros2 --features onnx-backend --test detector_ort`. The tiny Flatten graph checks both input paths, including padded BGR rows, channel order and confidence filtering. Validate accuracy and timing separately with the deployed model and target.
