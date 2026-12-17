"""
object_detect_core — the PURE, model-agnostic core of the ML object detector.

The classical `camera_detect` grounds COLOUR only, so it can say "something
red" but never "a cup". This tier adds the noun: an object-detection model
(COCO's 80 object classes) proposes boxes, and this module turns each box into an
ego-frame target the rest of the stack already understands (the same
`targets[]` row `camera_detect` emits, so `world_sightings` and `/plan` need no
change).

Everything that could put a wrong fact into memory is decided here, stdlib
only and host-tested (`test/test_object_detect_core.py`). The node does only
the pixel and tensor work; the model-specific decode is a separate step.

* **Position from depth, never from box size.** A box is placed by the robust
  (median) depth of its inner region, projected through the same
  `pixel_to_ego` as `camera_detect`. Too little valid depth in the box → the
  box is dropped, never placed at a guessed range.
* **Noun from the model, colour from the pixels.** The label is the class name
  (`"cup"`), prefixed by a colour only when one colour clearly dominates the
  box's own pixels (`"red cup"`). A mixed or colourless box stays `"cup"`.
  Neither word is ever invented.
* **People are not recorded by default.** `person` is excluded: remembering
  where people were is a different question from remembering where things
  are, and is not this detector's to answer.
* **An unusable frame says so.** As in `camera_detect`, a depth frame that is
  mostly invalid withholds the stamp, so consumers treat it as "did not look",
  never as "looked, saw nothing".

🔴 A DOER input. Targets are destinations and memory, never drivability: this
   tier emits no `detections` (the tighten-only corridor channel) at all.
"""

from __future__ import annotations

import hashlib
import math
from dataclasses import dataclass, field
from typing import Dict, FrozenSet, Iterable, List, Mapping, Optional, Sequence, Tuple

from kirra_safety.camera_detect_core import (
    CameraExtrinsics,
    CameraIntrinsics,
    known_colours,
    pixel_to_ego,
)

# The 80 COCO object classes by their official COCO category id (1..90,
# sparse: 12, 26, 29, 30, 45, 66, 68, 69, 71 and 83 are unused). RF-DETR's
# COCO checkpoints emit these ids directly as the logit index. A model with a
# different label map must ship its own.
COCO_CATEGORIES: Dict[int, str] = {
    1: "person",
    2: "bicycle",
    3: "car",
    4: "motorcycle",
    5: "airplane",
    6: "bus",
    7: "train",
    8: "truck",
    9: "boat",
    10: "traffic light",
    11: "fire hydrant",
    13: "stop sign",
    14: "parking meter",
    15: "bench",
    16: "bird",
    17: "cat",
    18: "dog",
    19: "horse",
    20: "sheep",
    21: "cow",
    22: "elephant",
    23: "bear",
    24: "zebra",
    25: "giraffe",
    27: "backpack",
    28: "umbrella",
    31: "handbag",
    32: "tie",
    33: "suitcase",
    34: "frisbee",
    35: "skis",
    36: "snowboard",
    37: "sports ball",
    38: "kite",
    39: "baseball bat",
    40: "baseball glove",
    41: "skateboard",
    42: "surfboard",
    43: "tennis racket",
    44: "bottle",
    46: "wine glass",
    47: "cup",
    48: "fork",
    49: "knife",
    50: "spoon",
    51: "bowl",
    52: "banana",
    53: "apple",
    54: "sandwich",
    55: "orange",
    56: "broccoli",
    57: "carrot",
    58: "hot dog",
    59: "pizza",
    60: "donut",
    61: "cake",
    62: "chair",
    63: "couch",
    64: "potted plant",
    65: "bed",
    67: "dining table",
    70: "toilet",
    72: "tv",
    73: "laptop",
    74: "mouse",
    75: "remote",
    76: "keyboard",
    77: "cell phone",
    78: "microwave",
    79: "oven",
    80: "toaster",
    81: "sink",
    82: "refrigerator",
    84: "book",
    85: "clock",
    86: "vase",
    87: "scissors",
    88: "teddy bear",
    89: "hair drier",
    90: "toothbrush",
}

DEFAULT_EXCLUDED = frozenset({"person"})


@dataclass(frozen=True)
class BoxDetection:
    """One model detection, in image pixels (x0,y0 top-left; x1,y1 bottom-right)."""

    class_id: int
    score: float
    x0: float
    y0: float
    x1: float
    y1: float


@dataclass(frozen=True)
class ObjectDetectConfig:
    """Thresholds. Every knob that decides what is recorded lives here."""

    min_score: float = 0.5
    # Share of the box's inner region that must carry a usable depth.
    min_depth_valid_fraction: float = 0.30
    # The inner region: the central share of the box's width and height, so a
    # box's edges (background, the table under the cup) do not set its depth.
    inner_fraction: float = 0.5
    max_range_m: float = 6.0
    # A colour names the object only if it covers this share of the box's
    # coloured pixels AND beats the runner-up by `colour_margin` times.
    colour_share: float = 0.5
    colour_margin: float = 2.0
    # ...and only if that many of the box's pixels are coloured at all.
    min_coloured_fraction: float = 0.15
    min_frame_valid_fraction: float = 0.20
    excluded: FrozenSet[str] = field(default_factory=lambda: DEFAULT_EXCLUDED)


def class_name(class_id: int,
               classes: Mapping[int, str] = COCO_CATEGORIES) -> Optional[str]:
    """The class name for a model id, or `None` for an id the map does not have."""
    if isinstance(class_id, bool) or not isinstance(class_id, int):
        return None
    return classes.get(class_id)


def inner_region(det: BoxDetection, cfg: ObjectDetectConfig):
    """The central `inner_fraction` of the box, as (x0, y0, x1, y1) pixels."""
    cx, cy = (det.x0 + det.x1) / 2.0, (det.y0 + det.y1) / 2.0
    hw = (det.x1 - det.x0) * cfg.inner_fraction / 2.0
    hh = (det.y1 - det.y0) * cfg.inner_fraction / 2.0
    return (cx - hw, cy - hh, cx + hw, cy + hh)


def robust_depth(samples: Iterable[float], total: int,
                 cfg: ObjectDetectConfig) -> Optional[float]:
    """Median of the valid depth samples (metres), or `None` if too few are valid.

    `samples` are the region's depths; invalid ones (0, NaN, out of range) are
    ignored but still count in `total`, so a mostly-empty region is refused.
    """
    if total <= 0:
        return None
    valid = sorted(d for d in samples
                   if isinstance(d, (int, float)) and math.isfinite(d)
                   and 0.0 < d <= cfg.max_range_m)
    if len(valid) / total < cfg.min_depth_valid_fraction:
        return None
    mid = len(valid) // 2
    return valid[mid] if len(valid) % 2 else (valid[mid - 1] + valid[mid]) / 2.0


def dominant_colour(colour_pixels: Dict[str, int], box_pixels: int,
                    cfg: ObjectDetectConfig) -> Optional[str]:
    """The one colour that clearly dominates a box, or `None`.

    `colour_pixels` counts the box's pixels inside each known colour's bands
    (`camera_detect_core.COLOUR_BANDS`). Unknown colour terms are ignored.
    """
    if box_pixels <= 0:
        return None
    known = set(known_colours())
    counts = sorted(((n, c) for c, n in colour_pixels.items()
                     if c in known and isinstance(n, int) and n > 0), reverse=True)
    if not counts:
        return None
    coloured = sum(n for n, _ in counts)
    if coloured / box_pixels < cfg.min_coloured_fraction:
        return None
    top, colour = counts[0]
    if top / coloured < cfg.colour_share:
        return None
    if len(counts) > 1 and top < cfg.colour_margin * counts[1][0]:
        return None
    return colour


def compose_label(noun: str, colour: Optional[str]) -> str:
    return f"{colour} {noun}" if colour else noun


def detection_to_target(
    det: BoxDetection,
    depth_m: Optional[float],
    colour: Optional[str],
    intr: CameraIntrinsics,
    extr: CameraExtrinsics,
    cfg: ObjectDetectConfig,
    classes: Mapping[int, str] = COCO_CATEGORIES,
) -> Optional[dict]:
    """One model box → a `targets[]` row, or `None` to drop it."""
    noun = class_name(det.class_id, classes)
    if noun is None or noun in cfg.excluded:
        return None
    if not (isinstance(det.score, (int, float)) and math.isfinite(det.score)
            and cfg.min_score <= det.score <= 1.0):
        return None
    if not all(math.isfinite(v) for v in (det.x0, det.y0, det.x1, det.y1)):
        return None
    if det.x1 <= det.x0 or det.y1 <= det.y0 or depth_m is None:
        return None
    u, v = (det.x0 + det.x1) / 2.0, (det.y0 + det.y1) / 2.0
    ego = pixel_to_ego(u, v, depth_m, intr, extr, cfg.max_range_m)
    if ego is None:
        return None
    x_m, y_m, _ = ego
    if x_m <= 0.0:
        return None
    return {
        "label": compose_label(noun, colour),
        "x": x_m,
        "y": y_m,
        "confidence": float(det.score),
    }


def build_object_frame(targets: Iterable[Optional[dict]], frame_valid_fraction: float,
                       stamp_ms: int, cfg: ObjectDetectConfig) -> dict:
    """The JSON the node publishes: `camera_detect`'s frame shape, targets only."""
    usable = (math.isfinite(frame_valid_fraction)
              and frame_valid_fraction >= cfg.min_frame_valid_fraction)
    kept: List[dict] = [t for t in targets if t is not None] if usable else []
    return {
        "usable": usable,
        "stamp_ms": int(stamp_ms) if usable else None,
        "frame_valid_fraction": (float(frame_valid_fraction)
                                 if math.isfinite(frame_valid_fraction) else 0.0),
        "detections": [],
        "targets": kept,
    }


# ---------------------------------------------------------------------------
# RF-DETR output decode (the model-specific step)
# ---------------------------------------------------------------------------

# RF-DETR's preprocessing: RGB, squashed (not letterboxed) to the model's
# square resolution, scaled to [0,1], then normalized by these ImageNet stats.
RFDETR_MEAN = (0.485, 0.456, 0.406)
RFDETR_STD = (0.229, 0.224, 0.225)
RFDETR_NANO_RESOLUTION = 384


def _sigmoid(x: float) -> float:
    if x >= 0:
        return 1.0 / (1.0 + math.exp(-x))
    e = math.exp(x)
    return e / (1.0 + e)


def decode_rfdetr(
    dets: Sequence[Sequence[float]],
    logits: Sequence[Sequence[float]],
    image_w: int,
    image_h: int,
    min_score: float,
    max_detections: int = 100,
) -> List[BoxDetection]:
    """Decode one image's RF-DETR ONNX outputs into pixel boxes.

    `dets` is `[Q][4]` normalized `cx, cy, w, h`; `logits` is `[Q][C]` raw class
    logits whose index is the COCO category id. Mirrors `rfdetr`'s
    `PostProcess`: a sigmoid per query/class pair, the pairs ranked by score
    (ties by ascending flattened index), boxes scaled by the ORIGINAL image
    size (the input was squashed, so x and y scale independently) and clamped
    to it. No NMS: a DETR's set prediction does not need it.

    Fail-closed: mismatched shapes, a non-finite box, or a bad image size
    yield no detections for that row or the whole image, never a guessed box.
    """
    if (image_w <= 0 or image_h <= 0 or len(dets) != len(logits)
            or not (0.0 < min_score <= 1.0) or max_detections <= 0):
        return []
    if not dets:
        return []
    n_classes = len(logits[0])
    if n_classes == 0 or any(len(row) != n_classes for row in logits):
        return []
    if any(len(box) != 4 for box in dets):
        return []
    scored: List[Tuple[float, int, int, int]] = []
    for q, row in enumerate(logits):
        for c, logit in enumerate(row):
            if not math.isfinite(logit):
                continue
            p = _sigmoid(logit)
            if p >= min_score:
                scored.append((-p, q * n_classes + c, q, c))
    scored.sort()
    out: List[BoxDetection] = []
    for neg_p, _, q, c in scored:
        if len(out) >= max_detections:
            break
        cx, cy, w, h = dets[q]
        if not all(math.isfinite(v) for v in (cx, cy, w, h)) or w <= 0 or h <= 0:
            continue
        x0 = min(max((cx - w / 2) * image_w, 0.0), float(image_w))
        x1 = min(max((cx + w / 2) * image_w, 0.0), float(image_w))
        y0 = min(max((cy - h / 2) * image_h, 0.0), float(image_h))
        y1 = min(max((cy + h / 2) * image_h, 0.0), float(image_h))
        out.append(BoxDetection(c, -neg_p, x0, y0, x1, y1))
    return out


# ---------------------------------------------------------------------------
# Startup and per-frame admission
# ---------------------------------------------------------------------------

def model_digest_matches(path: str, expected_sha256: str) -> bool:
    """Whether the model file's SHA-256 equals the pinned digest.

    The node refuses to start on a mismatch: a swapped or corrupted weights
    file would label things wrongly with full confidence.
    """
    want = (expected_sha256 or "").strip().lower()
    if len(want) != 64 or any(ch not in "0123456789abcdef" for ch in want):
        return False
    h = hashlib.sha256()
    try:
        with open(path, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
    except OSError:
        return False
    return h.hexdigest() == want


def frames_paired(color_stamp_ms: int, depth_stamp_ms: int, max_skew_ms: int) -> bool:
    """Whether a colour and a depth frame were taken close enough together.

    Boxes come from the colour frame and their range from the depth frame; on
    a moving robot a stale pairing would place every object where it was, not
    where it is.
    """
    if color_stamp_ms <= 0 or depth_stamp_ms <= 0 or max_skew_ms < 0:
        return False
    return abs(color_stamp_ms - depth_stamp_ms) <= max_skew_ms
