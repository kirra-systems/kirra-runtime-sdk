#!/usr/bin/env python3
"""Host tests for the ML object-detector core (no ROS, no model, no camera)."""

import math
import os
import sys

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), '..'))

from kirra_safety.camera_detect_core import CameraExtrinsics, CameraIntrinsics  # noqa: E402
from kirra_safety.object_detect_core import (  # noqa: E402
    COCO_CATEGORIES,
    decode_rfdetr,
    frames_paired,
    model_digest_matches,
    BoxDetection,
    ObjectDetectConfig,
    build_object_frame,
    class_name,
    compose_label,
    detection_to_target,
    dominant_colour,
    inner_region,
    robust_depth,
)

INTR = CameraIntrinsics(fx=520.0, fy=520.0, cx=320.0, cy=240.0)
LEVEL = CameraExtrinsics(x_m=0.10, y_m=0.0, z_m=0.20, pitch_rad=0.0)
CFG = ObjectDetectConfig()
CUP = 47  # COCO category id


def box(class_id=CUP, score=0.8, cx=320.0, cy=240.0, w=60.0, h=80.0):
    return BoxDetection(class_id, score, cx - w / 2, cy - h / 2, cx + w / 2, cy + h / 2)


def test_the_class_map_is_the_80_coco_categories_by_official_id():
    assert len(COCO_CATEGORIES) == 80 and min(COCO_CATEGORIES) == 1 and max(COCO_CATEGORIES) == 90
    assert class_name(47) == 'cup' and class_name(1) == 'person'
    assert class_name(12) is None and class_name(0) is None and class_name(91) is None
    assert class_name(True) is None and class_name(47.0) is None


def test_the_inner_region_is_the_centre_of_the_box():
    assert inner_region(box(w=60, h=80), CFG) == (305.0, 220.0, 335.0, 260.0)


def test_depth_is_the_median_of_valid_samples():
    assert robust_depth([1.0, 2.0, 5.0], 3, CFG) == 2.0
    assert robust_depth([1.0, 2.0, 3.0, 4.0], 4, CFG) == 2.5


def test_too_little_valid_depth_is_refused_never_guessed():
    assert robust_depth([2.0, 0.0, math.nan, 0.0], 4, CFG) is None   # 25% < 30%
    assert robust_depth([], 0, CFG) is None
    assert robust_depth([7.0, 7.0], 2, CFG) is None                  # beyond range


def test_a_clearly_dominant_colour_names_the_object():
    assert dominant_colour({'red': 600, 'blue': 50}, 1000, CFG) == 'red'


@pytest.mark.parametrize('counts,total', [
    ({'red': 300, 'blue': 200}, 1000),     # no clear winner
    ({'red': 100}, 1000),                  # too few coloured pixels: a grey/white cup
    ({}, 1000),
    ({'red': 600}, 0),
    ({'magenta': 900}, 1000),              # a colour the vocabulary does not ground
])
def test_no_colour_unless_one_clearly_dominates(counts, total):
    assert dominant_colour(counts, total, CFG) is None


def test_the_label_is_the_noun_with_a_seen_colour_or_the_bare_noun():
    assert compose_label('cup', 'red') == 'red cup'
    assert compose_label('cup', None) == 'cup'


def test_a_box_becomes_an_ego_frame_target():
    t = detection_to_target(box(), 2.0, 'red', INTR, LEVEL, CFG)
    assert t == {'label': 'red cup', 'x': pytest.approx(2.1), 'y': pytest.approx(0.0),
                 'confidence': 0.8}


def test_left_of_centre_is_positive_y():
    t = detection_to_target(box(cx=320.0 - 104.0), 2.0, None, INTR, LEVEL, CFG)
    assert t['label'] == 'cup' and t['y'] == pytest.approx(0.4)


@pytest.mark.parametrize('det,depth', [
    (box(class_id=1), 2.0),                       # a person: not recorded
    (box(class_id=12), 2.0),                      # an id the class map lacks
    (box(score=0.3), 2.0),                        # below the score floor
    (box(score=math.nan), 2.0),
    (box(score=1.5), 2.0),                        # not a probability
    (box(), None),                                # no usable depth
    (box(), 9.0),                                 # beyond range
    (box(w=0.0), 2.0),                            # degenerate box
    (BoxDetection(CUP, 0.8, math.inf, 0, 10, 10), 2.0),
])
def test_a_box_that_cannot_be_faithfully_placed_is_dropped(det, depth):
    assert detection_to_target(det, depth, None, INTR, LEVEL, CFG) is None


def test_people_can_be_admitted_only_by_explicit_config():
    cfg = ObjectDetectConfig(excluded=frozenset())
    assert detection_to_target(box(class_id=1), 2.0, None, INTR, LEVEL, cfg)['label'] == 'person'


def test_an_unusable_frame_withholds_its_stamp_and_targets():
    t = detection_to_target(box(), 2.0, None, INTR, LEVEL, CFG)
    f = build_object_frame([t], 0.05, 1234, CFG)
    assert f == {'usable': False, 'stamp_ms': None, 'frame_valid_fraction': 0.05,
                 'detections': [], 'targets': []}


def test_a_usable_frame_carries_targets_and_never_corridor_detections():
    t = detection_to_target(box(), 2.0, 'red', INTR, LEVEL, CFG)
    f = build_object_frame([t, None], 0.9, 1234, CFG)
    assert f['usable'] and f['stamp_ms'] == 1234 and f['detections'] == []
    assert [x['label'] for x in f['targets']] == ['red cup']


def test_the_frame_feeds_the_world_recorder_unchanged():
    from kirra_safety.world_sightings_core import MapPose, PoseHistory, frame_to_records
    poses = PoseHistory(keep_ms=2000)
    poses.add(MapPose(1.0, 1.0, 0.0, 1234))
    t = detection_to_target(box(), 2.0, 'red', INTR, LEVEL, CFG)
    records, drops = frame_to_records(build_object_frame([t], 0.9, 1234, CFG), poses,
                                      'r2-lab-v1', 'map', 100, None)
    assert drops == {} and [r['label'] for r in records] == ['red cup']


# --- RF-DETR decode ---------------------------------------------------------

def logit(p):
    return math.log(p / (1 - p))


def test_rfdetr_rows_become_pixel_boxes_ranked_by_score():
    low, none = logit(0.1), -20.0
    logits = [[none] * 91 for _ in range(3)]
    logits[0][CUP] = logit(0.9)
    logits[1][44] = logit(0.7)          # bottle
    logits[2][CUP] = low                # below the floor
    dets = [[0.5, 0.5, 0.2, 0.4], [0.25, 0.25, 0.1, 0.1], [0.9, 0.9, 0.1, 0.1]]
    out = decode_rfdetr(dets, logits, 640, 480, 0.5)
    assert [(d.class_id, round(d.score, 3)) for d in out] == [(CUP, 0.9), (44, 0.7)]
    cup = out[0]
    assert (cup.x0, cup.y0, cup.x1, cup.y1) == pytest.approx((256.0, 144.0, 384.0, 336.0))


def test_rfdetr_boxes_are_clamped_to_the_image():
    logits = [[-20.0] * 91]
    logits[0][CUP] = logit(0.9)
    [d] = decode_rfdetr([[0.0, 1.0, 0.4, 0.4]], logits, 100, 100, 0.5)
    assert (d.x0, d.y0, d.x1, d.y1) == pytest.approx((0.0, 80.0, 20.0, 100.0))


def test_one_query_can_carry_two_classes_and_max_detections_caps():
    logits = [[-20.0] * 91]
    logits[0][CUP], logits[0][46] = logit(0.8), logit(0.6)    # cup, wine glass
    assert [d.class_id for d in decode_rfdetr([[.5, .5, .1, .1]], logits, 10, 10, .5)] == [CUP, 46]
    assert [d.class_id for d in decode_rfdetr([[.5, .5, .1, .1]], logits, 10, 10, .5,
                                              max_detections=1)] == [CUP]


@pytest.mark.parametrize('dets,logits,w,h', [
    ([[.5, .5, .1, .1]], [[0.0] * 91, [0.0] * 91], 10, 10),   # shape mismatch
    ([[.5, .5, .1]], [[5.0] * 91], 10, 10),                    # a 3-value box
    ([[.5, .5, .1, .1]], [[5.0] * 91], 0, 10),                 # no image size
    ([[.5, .5, .1, .1], [.5, .5, .1, .1]], [[5.0] * 91, [5.0] * 90], 10, 10),  # ragged
])
def test_an_undecodable_output_yields_nothing(dets, logits, w, h):
    assert decode_rfdetr(dets, logits, w, h, 0.5) == []


def test_a_non_finite_box_or_logit_is_skipped_not_guessed():
    logits = [[-20.0] * 91, [-20.0] * 91]
    logits[0][CUP] = math.nan
    logits[1][CUP] = logit(0.9)
    out = decode_rfdetr([[.5, .5, .1, .1], [math.inf, .5, .1, .1]], logits, 10, 10, .5)
    assert out == []


# --- startup and pairing ----------------------------------------------------

def test_the_model_must_match_its_pinned_digest(tmp_path):
    import hashlib
    m = tmp_path / 'model.onnx'
    m.write_bytes(b'weights')
    good = hashlib.sha256(b'weights').hexdigest()
    assert model_digest_matches(str(m), good)
    assert model_digest_matches(str(m), good.upper())
    assert not model_digest_matches(str(m), hashlib.sha256(b'other').hexdigest())
    assert not model_digest_matches(str(m), '')
    assert not model_digest_matches(str(m), 'z' * 64)
    assert not model_digest_matches(str(tmp_path / 'missing.onnx'), good)


def test_colour_and_depth_must_be_taken_together():
    assert frames_paired(1000, 1040, 50)
    assert not frames_paired(1000, 1060, 50)
    assert not frames_paired(0, 1000, 50)
