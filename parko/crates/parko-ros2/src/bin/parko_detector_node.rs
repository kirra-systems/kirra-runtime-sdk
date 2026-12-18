//! Standalone perception process. No policy, governor or actuator publisher.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::{FutureExt, StreamExt};
use parko_ros2::image_shim::decode_r2r_image;
use parko_ros2::perception::{load_detector, CameraInput};
use r2r::sensor_msgs::msg::Image;
use r2r::std_msgs::msg::String as Message;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::var("PARKO_MODEL_PATH")?;
    let budget = std::env::var("PARKO_DETECTOR_MAX_AGE_MS")?.parse::<std::num::NonZeroU64>()?;
    let detector = load_detector(&path)?;
    let context = r2r::Context::create()?;
    let mut node = r2r::Node::create(context, "parko_detector", "parko")?;
    let qos = r2r::QosProfile {
        depth: 1,
        ..r2r::QosProfile::default()
    };
    let mut input = match std::env::var("PARKO_CAMERA_TOPIC") {
        Ok(topic) => {
            if topic.trim().is_empty() {
                return Err("PARKO_CAMERA_TOPIC cannot be blank".into());
            }
            let camera = CameraInput::new(
                &detector,
                &std::env::var("PARKO_CAMERA_ENCODING")?,
                &std::env::var("PARKO_CAMERA_LAYOUT")?,
            )?;
            let sensor_qos = r2r::QosProfile {
                depth: 1,
                ..r2r::QosProfile::sensor_data()
            };
            let mut sequence = 0u64;
            node.subscribe::<Image>(&topic, sensor_qos)?
                .map(move |msg| {
                    sequence = sequence.saturating_add(1);
                    let stamp = &msg.header.stamp;
                    let mut result = camera.observe_image(
                        sequence,
                        stamp.sec,
                        stamp.nanosec,
                        now_ms,
                        budget.get(),
                        |encoding| decode_r2r_image(&msg, encoding),
                    )?;
                    result["source_frame"] = msg.header.frame_id.into();
                    Ok(result)
                })
                .left_stream()
        }
        Err(std::env::VarError::NotPresent) => node
            .subscribe::<Message>("detector/input", qos.clone())?
            .map(|msg| detector.observe(&msg.data, now_ms, budget.get()))
            .right_stream(),
        Err(e) => return Err(e.into()),
    };
    let output = node.create_publisher::<Message>("detector/detections", qos)?;
    loop {
        node.spin_once(Duration::from_millis(10));
        let sample = match input.next().now_or_never() {
            None => continue,
            Some(None) => return Err("detector subscription closed".into()),
            Some(Some(sample)) => sample,
        };
        match sample {
            Ok(result) => output.publish(&Message {
                data: result.to_string(),
            })?,
            Err(error) => eprintln!("parko_detector: dropped sample: {error}"),
        }
    }
}
