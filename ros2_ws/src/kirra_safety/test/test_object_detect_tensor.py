#!/usr/bin/env python3
"""The RF-DETR tensor hop, against a synthetic ONNX model (no real weights).

Skipped where numpy, OpenCV, onnx or onnxruntime are not installed.
"""

import os
import sys

import pytest

np = pytest.importorskip('numpy')
cv2 = pytest.importorskip('cv2')
onnx = pytest.importorskip('onnx')
ort = pytest.importorskip('onnxruntime')

sys.path.insert(0, os.path.join(os.path.dirname(__file__), '..'))

from kirra_safety.object_detect_tensor import preprocess_rfdetr, run_rfdetr  # noqa: E402

CUP = 47


def test_preprocessing_is_rgb_chw_imagenet_normalized():
    bgr = np.zeros((48, 64, 3), dtype=np.uint8)
    bgr[:, :, 2] = 255                                  # pure red, in BGR order
    x = preprocess_rfdetr(bgr, 32)
    assert x.shape == (1, 3, 32, 32) and x.dtype == np.float32
    assert np.allclose(x[0, 0], (1 - 0.485) / 0.229, atol=1e-5)   # R first
    assert np.allclose(x[0, 1], -0.456 / 0.224, atol=1e-5)
    assert np.allclose(x[0, 2], -0.406 / 0.225, atol=1e-5)


def synthetic_rfdetr(path, res, dets, logits):
    """An ONNX graph with RF-DETR's interface: `input` → `dets`, `labels`.

    The outputs are constants, but each is multiplied by a zero-weighted mean
    of the input so ORT really consumes a tensor of the declared shape.
    """
    from onnx import TensorProto, helper, numpy_helper
    d = np.asarray(dets, dtype=np.float32)[None]
    lg = np.asarray(logits, dtype=np.float32)[None]
    nodes = [
        helper.make_node('ReduceMean', ['input'], ['m'], keepdims=0),
        helper.make_node('Mul', ['m', 'zero'], ['z']),
        helper.make_node('Add', ['dets_c', 'z'], ['dets']),
        helper.make_node('Add', ['labels_c', 'z'], ['labels']),
    ]
    graph = helper.make_graph(
        nodes, 'rfdetr_stub',
        [helper.make_tensor_value_info('input', TensorProto.FLOAT, [1, 3, res, res])],
        [helper.make_tensor_value_info('dets', TensorProto.FLOAT, list(d.shape)),
         helper.make_tensor_value_info('labels', TensorProto.FLOAT, list(lg.shape))],
        [numpy_helper.from_array(d, 'dets_c'), numpy_helper.from_array(lg, 'labels_c'),
         numpy_helper.from_array(np.zeros((), np.float32), 'zero')])
    model = helper.make_model(graph, opset_imports=[helper.make_opsetid('', 13)])
    model.ir_version = 8
    onnx.save(model, str(path))


def test_a_session_with_rfdetrs_interface_decodes_to_pixel_boxes(tmp_path):
    logits = np.full((2, 91), -20.0, dtype=np.float32)
    logits[0, CUP] = 2.0                                  # sigmoid ~0.88
    dets = [[0.5, 0.5, 0.25, 0.5], [0.1, 0.1, 0.1, 0.1]]
    path = tmp_path / 'stub.onnx'
    synthetic_rfdetr(path, 32, dets, logits)
    session = ort.InferenceSession(str(path), providers=['CPUExecutionProvider'])
    bgr = np.zeros((480, 640, 3), dtype=np.uint8)
    [d] = run_rfdetr(session, session.get_inputs()[0].name, bgr, 32, 0.5)
    assert d.class_id == CUP and round(d.score, 2) == 0.88
    assert (d.x0, d.y0, d.x1, d.y1) == pytest.approx((240.0, 120.0, 400.0, 360.0))
