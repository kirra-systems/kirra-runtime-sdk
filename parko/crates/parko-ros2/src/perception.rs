//! Perception-only inference on stamped, preprocessed sensor tensors.
//! Boxes remain in model coordinates. They confer no motion authority.

use parko_core::backend::{BackendError, InferenceBackend, ModelHandle};
use parko_core::detector::{run_detector_with_output_len, DetectorConfig};
use serde_json::{json, Value};

use crate::sensor_mapping::{SensorInputMapping, VectorMapping};

/// Fixed-shape, single-input detector. Bound the work before invoking NMS.
pub struct Detector {
    backend: Box<dyn InferenceBackend>,
    model: ModelHandle,
    mapping: VectorMapping,
    elements: usize,
    output_len: usize,
}

fn invalid(reason: &str) -> BackendError {
    BackendError::ExecutionFailure(reason.into())
}

impl Detector {
    #[cfg(any(test, feature = "onnx-backend", feature = "tensorrt-backend"))]
    fn new(backend: Box<dyn InferenceBackend>, model: ModelHandle) -> Result<Self, BackendError> {
        let mut inputs = model.input_shapes.iter();
        let (name, shape) = inputs.next().ok_or_else(|| invalid("missing input"))?;
        let elements = shape
            .iter()
            .try_fold(1usize, |n, &d| n.checked_mul(d))
            .ok_or_else(|| invalid("input size overflow"))?;
        if inputs.next().is_some() || shape.is_empty() || elements == 0 {
            return Err(invalid("expected one non-empty sensor tensor"));
        }
        let output = model
            .output_shapes
            .get("detections")
            .ok_or_else(|| invalid("missing detections output"))?;
        match output.as_slice() {
            [1..=1024, 6] | [1, 1..=1024, 6] => {}
            _ => return Err(invalid("expected detections [N,6] or [1,N,6], N=1..1024")),
        }
        let output_len = output.iter().product();
        let mapping = VectorMapping::new(name.clone());
        backend.warm_up(&model)?;
        Ok(Self {
            backend,
            model,
            mapping,
            elements,
            output_len,
        })
    }

    /// Process one stamped JSON sample. Check age on both sides of inference.
    /// Errors must be dropped, never published as an empty observation.
    pub fn observe(
        &self,
        message: &str,
        now_ms: impl Fn() -> u64,
        budget_ms: u64,
    ) -> Result<Value, BackendError> {
        let sample: Value = serde_json::from_str(message).map_err(|_| invalid("invalid JSON"))?;
        let id = sample["frame_id"]
            .as_u64()
            .ok_or_else(|| invalid("frame_id"))?;
        let stamp = sample["stamp_ms"]
            .as_u64()
            .ok_or_else(|| invalid("stamp_ms"))?;
        let fresh = || {
            stamp != 0
                && now_ms()
                    .checked_sub(stamp)
                    .is_some_and(|age| age <= budget_ms)
        };
        if !fresh() {
            return Err(invalid("stale or future sensor timestamp"));
        }
        let data = sample["data"].as_array().ok_or_else(|| invalid("data"))?;
        if data.len() != self.elements {
            return Err(BackendError::ShapeMismatch {
                expected: self.elements,
                got: data.len(),
            });
        }
        let values = data
            .iter()
            .map(|v| {
                v.as_f64()
                    .map(|n| n as f32)
                    .filter(|n| n.is_finite())
                    .ok_or_else(|| invalid("invalid sensor element"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let frame = self.mapping.to_frame(id, stamp, &values);
        let boxes = run_detector_with_output_len(
            self.backend.as_ref(),
            &self.model,
            &frame.payload,
            &DetectorConfig::default(),
            Some(self.output_len),
        )
        .map_err(|e| BackendError::ExecutionFailure(e.to_string()))?;
        if !fresh() {
            return Err(invalid("detector result expired"));
        }
        let detections: Vec<_> = boxes
            .iter()
            .map(|d| {
                let b = d.bbox;
                json!({
                    "class_id": d.class_id, "confidence": d.confidence,
                    "bbox": [b.cx, b.cy, b.w, b.h]
                })
            })
            .collect();
        Ok(json!({"frame_id": id, "stamp_ms": stamp, "detections": detections}))
    }
}

/// Register the compiled real factory once at process startup. The capture-free
/// registry and model loader must use exactly the same path for this process.
#[cfg(any(feature = "onnx-backend", feature = "tensorrt-backend"))]
pub fn load_detector(path: &str) -> Result<Detector, BackendError> {
    use std::sync::OnceLock;

    use parko_core::backend::BackendDescriptor;
    use parko_core::backend_selector::{register_backend_factory, BackendSelector};
    use parko_core::model_integrity::{verify_model_file, ModelAllowList};

    use crate::backend_select::{require_real_model_path, verify_backend_env, SelectedBackend};

    static PATH: OnceLock<String> = OnceLock::new();

    fn factory() -> Result<Box<dyn InferenceBackend>, BackendError> {
        let path = PATH.get().ok_or_else(|| invalid("detector path unset"))?;
        verify_model_file(path, &ModelAllowList::from_env())?;
        let backend = SelectedBackend::new(path)?;
        backend.validate_detector_signature()?;
        Ok(Box::new(backend))
    }

    verify_backend_env()?;
    require_real_model_path(path)?;
    if PATH.get_or_init(|| path.to_owned()) != path {
        return Err(invalid("detector process already bound to another model"));
    }
    #[cfg(feature = "tensorrt-backend")]
    let descriptor = BackendDescriptor::TensorRT;
    #[cfg(not(feature = "tensorrt-backend"))]
    let descriptor = BackendDescriptor::Cpu;
    register_backend_factory(descriptor.clone(), factory);
    let backend = BackendSelector::new(descriptor.clone())?.into_inner();
    if backend.descriptor() != descriptor {
        return Err(invalid("detector backend mismatch"));
    }
    let model = backend.load_model(path)?;
    Detector::new(backend, model)
}

/// Detector processes must never emit synthetic evidence.
#[cfg(not(any(feature = "onnx-backend", feature = "tensorrt-backend")))]
pub fn load_detector(_path: &str) -> Result<Detector, BackendError> {
    Err(BackendError::InitializationError(
        "build with onnx-backend or tensorrt-backend".into(),
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use parko_core::backend::BackendDescriptor;
    use parko_core::backends::mock::MockBackend;

    use super::*;

    const SAMPLE: &str = r#"{"frame_id":7,"stamp_ms":100,"data":[1,2]}"#;

    fn detector(output: Vec<f32>) -> Detector {
        let results = HashMap::from([("detections".to_string(), output)]);
        let backend = MockBackend::new(results, BackendDescriptor::Cpu);
        let mut model = backend.load_model("test").unwrap();
        model.input_shapes.insert("pixels".into(), vec![1, 2]);
        model.output_shapes.insert("detections".into(), vec![2, 6]);
        Detector::new(Box::new(backend), model).unwrap()
    }

    #[test]
    fn stamped_boxes_are_suppressed_by_class() {
        let d = detector(vec![
            1.0, 2.0, 4.0, 4.0, 0.9, 3.0, 1.0, 2.0, 4.0, 4.0, 0.7, 3.0,
        ]);
        let result = d.observe(SAMPLE, || 110, 10).unwrap();
        assert_eq!(result["stamp_ms"], 100);
        assert_eq!(result["frame_id"], 7);
        assert_eq!(result["detections"].as_array().unwrap().len(), 1);
        assert_eq!(result["detections"][0]["class_id"], 3);
    }

    #[test]
    fn stale_future_invalid_and_expired_inputs_do_not_publish() {
        let d = detector(vec![0.0; 12]);
        for data in ["[1]", "[1,null]", "[1,1e100]", "[1,2,3]"] {
            let sample = SAMPLE.replace("[1,2]", data);
            assert!(d.observe(&sample, || 100, 10).is_err());
        }
        assert!(d.observe(SAMPLE, || 99, 10).is_err());
        assert!(d.observe(SAMPLE, || 111, 10).is_err());
        let clock = std::cell::Cell::new(100);
        assert!(d.observe(SAMPLE, || clock.replace(111), 10).is_err());
        let result = d.observe(SAMPLE, || 100, 10).unwrap();
        assert_eq!(result["detections"], json!([]));
    }

    #[test]
    fn broken_output_is_distinct_from_an_empty_scene() {
        for raw in [vec![0.0; 6], vec![f32::NAN; 12], vec![0.75; 12]] {
            assert!(detector(raw).observe(SAMPLE, || 100, 10).is_err());
        }
    }

    #[cfg(not(any(feature = "onnx-backend", feature = "tensorrt-backend")))]
    #[test]
    fn mock_build_refuses_detector_startup() {
        assert!(load_detector("detector.onnx").is_err());
    }
}
