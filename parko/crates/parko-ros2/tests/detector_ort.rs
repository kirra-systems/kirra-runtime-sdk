//! Real CPU factory and inference. The ORT-provisioned CI lane requires this test.
#![cfg(all(feature = "onnx-backend", not(feature = "tensorrt-backend")))]

use parko_ros2::perception::load_detector;

// ONNX IR 8, opset 13. Identity(pixels: float[1,6]) -> detections: float[1,6].
// This exercises tensor routing and actual runtime execution without model weights.
const MODEL: &[u8] = b"\x08\x08:b\x0a\x1e\x0a\x06pixels\x12\x0adetections\x22\x08Identity\x12\x08detectorZ\x18\x0a\x06pixels\x12\x0e\x0a\x0c\x08\x01\x12\x08\x0a\x02\x08\x01\x0a\x02\x08\x06b\x1c\x0a\x0adetections\x12\x0e\x0a\x0c\x08\x01\x12\x08\x0a\x02\x08\x01\x0a\x02\x08\x06B\x02\x10\x0d";

#[test]
fn cpu_factory_runs_sensor_tensor_through_ort() {
    if std::env::var_os("ORT_DYLIB_PATH").is_none() {
        assert!(std::env::var_os("PARKO_ONNX_REQUIRE_ORT").is_none());
        return;
    }
    let path = std::env::temp_dir().join(format!("parko-detector-{}.onnx", std::process::id()));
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
}
