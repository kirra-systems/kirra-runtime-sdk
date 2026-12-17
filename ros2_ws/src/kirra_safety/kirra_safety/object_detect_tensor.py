"""
object_detect_tensor — the RF-DETR tensor hop (numpy + OpenCV + ONNX Runtime).

Split from the node so the preprocessing and the session call can be tested
without ROS (`test/test_object_detect_tensor.py`, skipped where numpy, cv2 or
onnxruntime are not installed). Decisions stay in `object_detect_core`.
"""

import cv2
import numpy as np

from kirra_safety.object_detect_core import RFDETR_MEAN, RFDETR_STD, decode_rfdetr

_MEAN = np.array(RFDETR_MEAN, dtype=np.float32).reshape(3, 1, 1)
_STD = np.array(RFDETR_STD, dtype=np.float32).reshape(3, 1, 1)


def preprocess_rfdetr(bgr: np.ndarray, resolution: int) -> np.ndarray:
    """BGR uint8 HxWx3 → the `1x3xRxR` float32 RF-DETR input.

    RGB order, squashed (not letterboxed) to the square resolution, scaled to
    [0,1], normalized by the ImageNet stats — `rfdetr`'s export preprocessing.
    """
    rgb = cv2.cvtColor(bgr, cv2.COLOR_BGR2RGB)
    x = cv2.resize(rgb, (resolution, resolution), interpolation=cv2.INTER_LINEAR)
    x = (x.astype(np.float32) / 255.0).transpose(2, 0, 1)
    return ((x - _MEAN) / _STD)[None].astype(np.float32)


def run_rfdetr(session, input_name: str, bgr: np.ndarray, resolution: int,
               min_score: float):
    """One frame through the model → `BoxDetection`s in the frame's pixels."""
    dets, labels = session.run(['dets', 'labels'],
                               {input_name: preprocess_rfdetr(bgr, resolution)})
    if dets.ndim != 3 or labels.ndim != 3 or dets.shape[0] < 1 or labels.shape[0] < 1:
        return []
    h, w = bgr.shape[:2]
    return decode_rfdetr(dets[0].tolist(), labels[0].tolist(), w, h, min_score)
