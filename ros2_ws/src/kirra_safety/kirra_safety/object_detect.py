#!/usr/bin/env python3
"""
object_detect — the ML object detector NODE (RF-DETR over ONNX Runtime).

The classical `camera_detect` grounds colour only. This node adds the noun: it
runs an RF-DETR COCO model on the colour frame, places each box with the
registered depth frame, names its colour from the box's own pixels, and
publishes `camera_detect`'s frame shape (targets only) on `~/detections`:

    {"usable": true, "stamp_ms": 1234, "frame_valid_fraction": 0.87,
     "detections": [],
     "targets": [ {"label": "red cup", "x": 2.4, "y": 0.3, "confidence": 0.83} ]}

`world_sightings` records those targets into Kirra World; point its
`detections_topic` here. Every decision lives in the pure core
(`object_detect_core.py`); this file does tensors and pixels.

    ros2 run kirra_safety object_detect --ros-args \
      -p model_path:=/opt/kirra/models/rf-detr-nano.onnx \
      -p model_sha256:=<sha256 of that file> \
      -p mount_x_m:=0.10 -p mount_z_m:=0.20 -p mount_pitch_deg:=15.0

Fail-closed at startup: no model, a digest mismatch, a requested execution
provider that is not available (no silent fall-back to the CPU), or a model
without the `dets`/`labels` outputs → the node refuses to start.

🔴 A DOER input. It publishes no corridor `detections`, so it can never tighten
   or loosen drivability; its targets are memory and destinations only.
"""

import json
import math

import rclpy
from rclpy.node import Node
from rclpy.qos import HistoryPolicy, QoSProfile, ReliabilityPolicy
from sensor_msgs.msg import CameraInfo, Image
from std_msgs.msg import String

from kirra_safety.camera_detect_core import (
    CameraExtrinsics,
    CameraIntrinsics,
    colour_bands,
    known_colours,
)
from kirra_safety.object_detect_core import (
    RFDETR_NANO_RESOLUTION,
    ObjectDetectConfig,
    build_object_frame,
    detection_to_target,
    dominant_colour,
    frames_paired,
    inner_region,
    model_digest_matches,
    robust_depth,
)

try:
    import cv2
    import numpy as np
    import onnxruntime as ort

    from kirra_safety.object_detect_tensor import run_rfdetr
    DEPS_AVAILABLE = True
except ImportError:  # pragma: no cover - exercised only on a box without them
    DEPS_AVAILABLE = False

IMAGE_QOS = QoSProfile(
    reliability=ReliabilityPolicy.BEST_EFFORT,
    history=HistoryPolicy.KEEP_LAST,
    depth=1,
)

# Pixels sampled per box for depth and colour: bounds the per-box cost.
MAX_SAMPLES = 4096


def _stamp_ms(msg) -> int:
    return int(msg.header.stamp.sec * 1000 + msg.header.stamp.nanosec // 1_000_000)


class ObjectDetect(Node):
    def __init__(self):
        super().__init__('object_detect')
        p = self.declare_parameter
        p('color_topic', '/camera/color/image_raw')
        p('depth_topic', '/camera/depth/image_raw')
        p('info_topic', '/camera/color/camera_info')
        p('detections_topic', '~/detections')
        p('detect_hz', 5.0)
        p('model_path', '')
        p('model_sha256', '')
        p('resolution', RFDETR_NANO_RESOLUTION)
        p('providers', ['CUDAExecutionProvider'])
        p('mount_x_m', 0.10)
        p('mount_y_m', 0.0)
        p('mount_z_m', 0.20)
        p('mount_pitch_deg', 0.0)
        p('min_score', 0.5)
        p('max_range_m', 6.0)
        p('max_color_depth_skew_ms', 50)
        p('min_frame_valid_fraction', 0.20)
        p('record_people', False)
        g = lambda name: self.get_parameter(name).value  # noqa: E731

        if not DEPS_AVAILABLE:
            self._fatal('python3-opencv, numpy and onnxruntime are required')
        model_path, digest = g('model_path'), g('model_sha256')
        if not model_path or not digest:
            self._fatal('model_path and model_sha256 are required (no default model)')
        if not model_digest_matches(model_path, digest):
            self._fatal(f'{model_path} does not match the pinned model_sha256')
        providers = list(g('providers'))
        missing = [pv for pv in providers if pv not in ort.get_available_providers()]
        if not providers or missing:
            self._fatal(f'execution provider(s) {missing or providers} not available '
                        f'(have {ort.get_available_providers()}); refusing a silent fall-back')
        self._session = ort.InferenceSession(model_path, providers=providers)
        outputs = {o.name for o in self._session.get_outputs()}
        if not {'dets', 'labels'} <= outputs:
            self._fatal(f'model outputs {sorted(outputs)} lack dets/labels: not an RF-DETR export')
        self._input = self._session.get_inputs()[0].name
        self._res = int(g('resolution'))

        self._extr = CameraExtrinsics(
            x_m=g('mount_x_m'), y_m=g('mount_y_m'), z_m=g('mount_z_m'),
            pitch_rad=math.radians(g('mount_pitch_deg')))
        self._cfg = ObjectDetectConfig(
            min_score=float(g('min_score')),
            max_range_m=float(g('max_range_m')),
            min_frame_valid_fraction=float(g('min_frame_valid_fraction')),
            **({'excluded': frozenset()} if g('record_people') else {}))
        self._skew_ms = int(g('max_color_depth_skew_ms'))

        self._intr = None
        self._color = None
        self._depth = None
        self._pub = self.create_publisher(String, g('detections_topic'), 10)
        self.create_subscription(Image, g('color_topic'), self._on_color, IMAGE_QOS)
        self.create_subscription(Image, g('depth_topic'), self._on_depth, IMAGE_QOS)
        self.create_subscription(CameraInfo, g('info_topic'), self._on_info, 10)
        self.create_timer(1.0 / float(g('detect_hz')), self._tick)
        self.get_logger().info(
            f'object_detect: {model_path} on {providers} at {self._res}px -> '
            f'{g("detections_topic")}')

    def _fatal(self, why):
        self.get_logger().fatal(f'object_detect refusing to start: {why}')
        raise SystemExit(2)

    def _on_info(self, msg: CameraInfo):
        k = list(msg.k)
        if len(k) >= 6:
            self._intr = CameraIntrinsics(fx=k[0], fy=k[4], cx=k[2], cy=k[5])

    def _on_color(self, msg: Image):
        self._color = msg

    def _on_depth(self, msg: Image):
        self._depth = msg

    def _publish(self, targets, valid_fraction, stamp_ms):
        frame = build_object_frame(targets, valid_fraction, stamp_ms, self._cfg)
        self._pub.publish(String(data=json.dumps(frame)))
        return frame

    def _unusable(self, why):
        self.get_logger().debug(f'unusable frame: {why}')
        self._publish([], 0.0, 0)

    # Image decoding mirrors camera_detect: unknown encodings are refused.
    @staticmethod
    def _depth_metres(msg):
        enc = msg.encoding.lower()
        if enc in ('16uc1', 'mono16'):
            raw = np.frombuffer(msg.data, dtype=np.uint16).reshape(msg.height, msg.width)
            d = raw.astype(np.float32) / 1000.0
            d[raw == 0] = np.nan
            return d
        if enc == '32fc1':
            d = np.frombuffer(msg.data, dtype=np.float32).reshape(
                msg.height, msg.width).astype(np.float32).copy()
            d[~np.isfinite(d) | (d <= 0.0)] = np.nan
            return d
        return None

    @staticmethod
    def _bgr(msg):
        enc = msg.encoding.lower()
        if enc in ('bgr8', 'rgb8'):
            a = np.frombuffer(msg.data, dtype=np.uint8).reshape(msg.height, msg.width, 3)
            return a if enc == 'bgr8' else a[:, :, ::-1]
        return None

    def _infer(self, bgr):
        return run_rfdetr(self._session, self._input, bgr, self._res, self._cfg.min_score)

    def _box_depth(self, depth, det):
        x0, y0, x1, y1 = (int(round(v)) for v in inner_region(det, self._cfg))
        region = depth[max(y0, 0):max(y1, 0), max(x0, 0):max(x1, 0)].ravel()
        if region.size == 0:
            return None
        step = max(1, region.size // MAX_SAMPLES)
        sample = region[::step]
        return robust_depth(sample.tolist(), int(sample.size), self._cfg)

    def _box_colour(self, hsv, det):
        x0, y0, x1, y1 = (int(round(v)) for v in (det.x0, det.y0, det.x1, det.y1))
        box = hsv[max(y0, 0):max(y1, 0), max(x0, 0):max(x1, 0)]
        if box.size == 0:
            return None
        counts = {}
        for colour in known_colours():
            mask = None
            for lo, hi in colour_bands(colour):
                m = cv2.inRange(box, np.array(lo, np.uint8), np.array(hi, np.uint8))
                mask = m if mask is None else cv2.bitwise_or(mask, m)
            counts[colour] = int(cv2.countNonZero(mask))
        return dominant_colour(counts, int(box.shape[0] * box.shape[1]), self._cfg)

    def _tick(self):
        if self._intr is None or not self._intr.valid():
            return self._unusable('no-camera_info')
        if self._color is None or self._depth is None:
            return self._unusable('awaiting-frames')
        color_msg, depth_msg = self._color, self._depth
        if not frames_paired(_stamp_ms(color_msg), _stamp_ms(depth_msg), self._skew_ms):
            return self._unusable('colour and depth frames too far apart')
        depth, bgr = self._depth_metres(depth_msg), self._bgr(color_msg)
        if depth is None or bgr is None:
            return self._unusable(f'encoding {color_msg.encoding}/{depth_msg.encoding}')
        if depth.shape[:2] != bgr.shape[:2]:
            return self._unusable('depth not registered to colour')
        finite = np.isfinite(depth) & (depth <= self._cfg.max_range_m)
        valid_fraction = float(finite.mean()) if depth.size else 0.0

        hsv = cv2.cvtColor(bgr, cv2.COLOR_BGR2HSV)
        targets = [
            detection_to_target(det, self._box_depth(depth, det), self._box_colour(hsv, det),
                                self._intr, self._extr, self._cfg)
            for det in self._infer(bgr)
        ]
        frame = self._publish(targets, valid_fraction, _stamp_ms(depth_msg))
        self.get_logger().debug(
            f'usable={frame["usable"]} targets={[t["label"] for t in frame["targets"]]}')


def main(args=None):
    rclpy.init(args=args)
    node = ObjectDetect()
    try:
        rclpy.spin(node)
    except KeyboardInterrupt:
        pass
    finally:
        node.destroy_node()
        rclpy.try_shutdown()


if __name__ == '__main__':
    main()
