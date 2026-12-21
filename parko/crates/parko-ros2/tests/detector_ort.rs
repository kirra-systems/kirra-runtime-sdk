//! Real CPU factory and inference. The ORT-provisioned CI lane requires this test.
#![cfg(all(feature = "onnx-backend", not(feature = "tensorrt-backend")))]

use parko_ros2::image_shim::decode_image;
use parko_ros2::perception::{load_detector, CameraInput};

// ONNX IR 8, opset 13. Flatten(pixels: float[1,3,2,1]) -> detections: float[1,6].
// This exercises tensor routing and actual runtime execution without model weights.
const MODEL: &[u8] = b"\x08\x08:i\x0a\x1d\x0a\x06pixels\x12\x0adetections\x22\x07Flatten\x12\x08detectorZ \x0a\x06pixels\x12\x16\x0a\x14\x08\x01\x12\x10\x0a\x02\x08\x01\x0a\x02\x08\x03\x0a\x02\x08\x02\x0a\x02\x08\x01b\x1c\x0a\x0adetections\x12\x0e\x0a\x0c\x08\x01\x12\x08\x0a\x02\x08\x01\x0a\x02\x08\x06B\x02\x10\x0d";

// Identity with a symbolic batch, integer identity, and a float identity
// with an additional int64 ArgMax output, respectively.
const DYNAMIC: &[u8] = b"\x08\x08:d\x0a\x1e\x0a\x06pixels\x12\x0adetections\x22\x08Identity\x12\x08detectorZ\x19\x0a\x06pixels\x12\x0f\x0a\x0d\x08\x01\x12\x09\x0a\x03\x12\x01N\x0a\x02\x08\x06b\x1d\x0a\x0adetections\x12\x0f\x0a\x0d\x08\x01\x12\x09\x0a\x03\x12\x01N\x0a\x02\x08\x06B\x02\x10\x0d";
const INTEGER: &[u8] = b"\x08\x08:b\x0a\x1e\x0a\x06pixels\x12\x0adetections\x22\x08Identity\x12\x08detectorZ\x18\x0a\x06pixels\x12\x0e\x0a\x0c\x08\x07\x12\x08\x0a\x02\x08\x01\x0a\x02\x08\x06b\x1c\x0a\x0adetections\x12\x0e\x0a\x0c\x08\x07\x12\x08\x0a\x02\x08\x01\x0a\x02\x08\x06B\x02\x10\x0d";
const AUXILIARY: &[u8] = b"\x08\x08:\x90\x01\x0a\x1e\x0a\x06pixels\x12\x0adetections\x22\x08Identity\x12\x08detectorZ\x18\x0a\x06pixels\x12\x0e\x0a\x0c\x08\x01\x12\x08\x0a\x02\x08\x01\x0a\x02\x08\x06b\x1c\x0a\x0adetections\x12\x0e\x0a\x0c\x08\x01\x12\x08\x0a\x02\x08\x01\x0a\x02\x08\x06\x0a\x15\x0a\x06pixels\x12\x03idx\x22\x06ArgMaxb\x15\x0a\x03idx\x12\x0e\x0a\x0c\x08\x07\x12\x08\x0a\x02\x08\x01\x0a\x02\x08\x06B\x02\x10\x0d";

#[test]
fn cpu_factory_runs_sensor_tensor_through_ort() {
    if std::env::var_os("ORT_DYLIB_PATH").is_none() {
        assert!(std::env::var_os("PARKO_ONNX_REQUIRE_ORT").is_none());
        return;
    }
    let path = std::env::temp_dir().join(format!("parko-detector-{}.onnx", std::process::id()));
    for graph in [DYNAMIC, INTEGER, AUXILIARY] {
        std::fs::write(&path, graph).unwrap();
        let backend = parko_onnx::OrtBackend::new(path.to_str().unwrap()).unwrap();
        assert!(backend.validate_detector_signature().is_err());
    }
    std::fs::write(&path, MODEL).unwrap();
    let loaded = load_detector(path.to_str().unwrap());
    std::fs::remove_file(path).unwrap();
    let detector = loaded.unwrap();
    let input = r#"{"frame_id":42,"stamp_ms":100,"data":[1,2,3,4,0.9,7]}"#;
    let result = detector.observe(input, || 101, 10).unwrap();
    assert_eq!(result["frame_id"], 42);
    assert_eq!(result["detections"][0]["class_id"], 7);
    let other = input.replace("0.9", "0.1");
    let result = detector.observe(&other, || 101, 10).unwrap();
    assert_eq!(result["detections"], serde_json::json!([]));

    // Two padded BGR rows become [R0, R1, G0, G1, B0, B1] in the model.
    // Flatten exposes those six values as a single detection.
    let camera = CameraInput::new(&detector, "bgr8", "nchw").unwrap();
    let bytes = [255, 255, 0, 42, 0, 255, 255, 42];
    let result = camera
        .observe_image(
            43,
            0,
            100_000_000,
            || 101,
            10,
            |encoding| decode_image(&bytes, "bgr8", 1, 2, 4, false, encoding),
        )
        .unwrap();
    let detection = &result["detections"][0];
    assert_eq!(detection["bbox"], serde_json::json!([0.0, 1.0, 1.0, 1.0]));
    assert_eq!(detection["confidence"], 1.0);
    assert_eq!(detection["class_id"], 0);
}
