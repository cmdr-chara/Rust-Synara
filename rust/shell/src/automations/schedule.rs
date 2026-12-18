use serde_json::{json, Value};

pub(super) fn recurring(
    kind: &str,
    amount: i64,
    seconds: bool,
    day: i64,
    time: &str,
    zone: &str,
    cron: &str,
) -> Value {
    let zone = zone.trim();
    match kind {
        "hourly" => json!({"type":"interval","everySeconds":3600}),
        "custom" => {
            json!({"type":"interval","everySeconds":amount.max(1) * if seconds {1} else {60}})
        }
        "daily" | "weekdays" => json!({"type":kind,"timeOfDay":time,"timezone":zone}),
        "weekly" => {
            json!({"type":kind,"dayOfWeek":day.clamp(0,6),"timeOfDay":time,"timezone":zone})
        }
        "cron" => {
            let expression = if cron.trim().is_empty() {
                "0 9 * * *"
            } else {
                cron.trim()
            };
            json!({"type":"cron","expression":expression,"timezone":zone})
        }
        _ => json!({"type":"manual"}),
    }
}
