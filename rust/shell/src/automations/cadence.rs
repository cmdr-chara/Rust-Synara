use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};
use std::ops::Range;

macro_rules! pattern {
    ($source:expr) => {{
        static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new($source).expect("static cadence pattern")
        });
        &*RE
    }};
}

fn duration(text: &str, now: DateTime<Utc>) -> Option<(Value, Range<usize>)> {
    let interval = pattern!(
        r"(?i)\b(in|tra|fra|every|each|ogni) (?:([0-9]{1,4}) *)?(seconds?|secs?|secondi|secondo|minutes?|mins?|minuti|minuto|hours?|hrs?|ore|ora|days?|giorni|giorno|[smhdg])\b"
    );
    for parts in interval.captures_iter(text) {
        let whole = parts.get(0)?;
        let once = matches!(parts[1].to_ascii_lowercase().as_str(), "in" | "tra" | "fra");
        let factor = match parts[3].to_ascii_lowercase().as_bytes().first()? {
            b's' => 1,
            b'm' => 60,
            b'h' | b'o' => 3600,
            _ => 86400,
        };
        let count = if let Some(amount) = parts.get(2) {
            amount.as_str().parse::<i64>().ok()?
        } else {
            let remainder = &text[whole.end()..];
            let leading = whole.start() == 0 && pattern!(r"(?i)^ *(?:,|(?:and|to|then|check|verify|monitor|watch|remind|notify|alert|tell|controlla|verifica|monitora|avvisami|ricordami)\b)").is_match(remainder);
            if once || factor == 86400 || !(leading || remainder.is_empty()) {
                continue;
            }
            1
        };
        let seconds = count * factor;
        if seconds == 0 || (once && seconds < 5) {
            continue;
        }
        let schedule = if once {
            let at = now.checked_add_signed(chrono::Duration::seconds(seconds))?;
            json!({"type":"once","runAt": at.to_rfc3339_opts(SecondsFormat::Millis, true)})
        } else {
            json!({"type":"interval","everySeconds":seconds})
        };
        return Some((schedule, whole.range()));
    }
    None
}

fn weekday(token: &str) -> Option<u8> {
    Some(match token {
        "sunday" | "sun" | "domenica" => 0,
        "monday" | "mon" | "lunedi" | "lunedì" => 1,
        "tuesday" | "tue" | "martedi" | "martedì" => 2,
        "wednesday" | "wed" | "mercoledi" | "mercoledì" => 3,
        "thursday" | "thu" | "giovedi" | "giovedì" => 4,
        "friday" | "fri" | "venerdi" | "venerdì" => 5,
        "saturday" | "sat" | "sabato" => 6,
        _ => return None,
    })
}

fn clock(text: &str, italian: bool) -> Option<(String, usize)> {
    let prefix = if italian {
        pattern!(r"(?i)^ (alle|a)\b")
    } else {
        pattern!(r"(?i)^ at\b")
    };
    let Some(at) = prefix.find(text) else {
        return Some(("09:00".into(), 0));
    };
    let parts = pattern!(r"(?i)^ ([01]?[0-9]|2[0-3])(?::([0-5][0-9]))?(?: *(am|pm))?\b")
        .captures(&text[at.end()..])?;
    let mut hour = parts[1].parse::<u8>().ok()?;
    if let Some(period) = parts.get(3) {
        if hour > 12 {
            return None;
        }
        hour = hour % 12
            + if period.as_str().eq_ignore_ascii_case("pm") {
                12
            } else {
                0
            };
    }
    let minute = parts.get(2).map_or("00", |m| m.as_str());
    Some((
        format!("{hour:02}:{minute}"),
        at.end() + parts.get(0)?.end(),
    ))
}

// Return the original byte span so the saved prompt keeps its spelling and accents.
pub(super) fn parse(text: &str, now: DateTime<Utc>) -> Option<(Value, Range<usize>)> {
    if pattern!(r"(?i)\b(between|around|circa|verso)\b").is_match(text) {
        return None;
    }
    if let Some(parts) = pattern!(r"(?i)\bcron ([*/0-9,-]+(?: [*/0-9,-]+){4})").captures(text) {
        let m = parts.get(0)?;
        if m.end() == text.len() || text[m.end()..].starts_with(' ') {
            return Some((json!({"type":"cron","expression": &parts[1]}), m.range()));
        }
    }
    if let Some(result) = duration(text, now) {
        return Some(result);
    }
    let calendar = pattern!(
        r"(?i)\b(weekdays|every weekday|workdays|giorni lavorativi|ogni giorno lavorativo|daily|every day|ogni giorno|tutti i giorni|(?:every|ogni) [\p{L}]+)\b"
    );
    for m in calendar.find_iter(text) {
        let phrase = m.as_str().to_lowercase();
        let italian = phrase.starts_with("ogni") || phrase.contains("giorni");
        let (time, end) = clock(&text[m.end()..], italian)?;
        let value = match phrase.as_str() {
            "daily" | "every day" | "ogni giorno" | "tutti i giorni" => {
                json!({"type":"daily","timeOfDay":time})
            }
            "weekdays"
            | "every weekday"
            | "workdays"
            | "giorni lavorativi"
            | "ogni giorno lavorativo" => json!({"type":"weekdays","timeOfDay":time}),
            _ => {
                let Some(day) = phrase.split_whitespace().last().and_then(weekday) else {
                    continue;
                };
                json!({"type":"weekly","dayOfWeek":day,"timeOfDay":time})
            }
        };
        return Some((value, m.start()..m.end() + end));
    }
    None
}
