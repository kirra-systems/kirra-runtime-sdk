//! Standalone perception process. No policy, governor or actuator publisher.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::{FutureExt, StreamExt};
use parko_ros2::perception::load_detector;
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
    let mut input = node.subscribe::<Message>("detector/input", qos.clone())?;
    let output = node.create_publisher::<Message>("detector/detections", qos)?;
    loop {
        node.spin_once(Duration::from_millis(10));
        let sample = match input.next().now_or_never() {
            None => continue,
            Some(None) => return Err("detector subscription closed".into()),
            Some(Some(sample)) => sample,
        };
        match detector.observe(&sample.data, now_ms, budget.get()) {
            Ok(result) => output.publish(&Message {
                data: result.to_string(),
            })?,
            Err(error) => eprintln!("parko_detector: dropped sample: {error}"),
        }
    }
}
