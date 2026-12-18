use super::{cadence, markers};
use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;

static POLITE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)^(?:(?:can|could|would|will|should) you(?: please)?|(?:puoi|potresti)(?: per favore)?) (?:(?:to|di|che) )?"
).unwrap()
});
static CREATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)^(?:please )?(?:(?:make|create|set up|setup|add|start|build) (?:an? )?automation|schedule (?:an? )?(?:automation|task|job|check|monitor)|(?:crea|creare|aggiungi|imposta|fai) (?:un[' ]?)?(?:automazione|task|controllo|monitoraggio))\b(?: (?:for (?:me|myself)|per (?:me|noi)))?(?: (?:where|that|to|which|che|per|dove))?"
).unwrap()
});
static ACTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)^(?:(?:every|each|ogni) (?:seconds?|secs?|secondi|secondo|minutes?|mins?|minuti|minuto|hours?|hrs?|ore|ora|[smh]) )?(?:check|verify|monitor|watch|remind|notify|alert|tell me|controlla|verifica|monitora|avvisami|ricordami)\b"
).unwrap()
});
static QUESTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)^tell me (what|why|how|who|when|where|which|qual|quale|quali|cosa|come|perche|dove|quando|chi)\b"
).unwrap()
});
static WORKTREE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:(?:in|on|with|using|su|con) (?:a |un )?(?:new |nuovo )?|new |nuovo )worktree\b",
    )
    .unwrap()
});
static STANDALONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(?:(?:(?:run|create|make|start|save|crea|fai|avvia) (?:it )?(?:as )?(?:a |un )?)?standalone(?: automation)?|separate (?:run|automation|task)|(?:as|in|into|inside|within) (?:a )?(?:new|separate) run|for (?:every|each|all) (?:new )?chats?|(?:per|in) ogni (?:nuova )?chat)\b"
).unwrap()
});
static LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(?:for |per |(?:a )?total of |(?:per )?un totale di )([0-9]{1,4}) (?:times?|runs?|iterations?|turns?|volte|iterazioni|giri)(?: (?:in )?totale?)?\b|\b([0-9]{1,4}) (?:times?|runs?|iterations?|turns?|volte|iterazioni|giri) (?:(?:in )?totale?|overall)\b"
).unwrap()
});
static STOP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(?:stop when|until|finch[eé]|fino a quando) (.+?)(?:[.!?] |$)|\b(?:if|quando) (.+?), *(?:stop|fermati)\b"
).unwrap()
});

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn name(prompt: &str) -> String {
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)https?://\S+").unwrap());
    static SUBJECT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?i)\b(?:check|verify|monitor|watch|controlla|verifica|monitora) (?:if |whether |se )?(.+?) (?:is|are|e|available|disponibile|disponibili|in stock)\b"
    ).unwrap()
    });
    let text = normalize(&URL.replace_all(prompt, " "));
    let sentence = |s: &str| {
        let mut chars = s.chars();
        chars
            .next()
            .map(|first| format!("{}{}", first.to_uppercase(), chars.as_str()))
            .unwrap_or_else(|| "Chat automation".into())
    };
    let title = if let Some(parts) = SUBJECT.captures(&text) {
        format!("Check {} availability", sentence(&parts[1]))
    } else {
        let seed = ACTION.replace(&text, "");
        let seed = seed.trim_start();
        sentence(seed.strip_prefix("me ").unwrap_or(seed))
    };
    if title.encode_utf16().count() <= 120 {
        return title;
    }
    let units: Vec<_> = title.encode_utf16().take(119).collect();
    format!("{}...", String::from_utf16_lossy(&units).trim_end())
}

#[derive(Debug)]
pub(super) struct Intent {
    pub message: String,
    pub prompt: String,
    pub schedule: Value,
    pub limit: Option<i64>,
    pub stop: String,
    pub mode: &'static str,
    pub worktree: bool,
}

impl Intent {
    pub fn parse(text: &str, now: DateTime<Utc>) -> Option<Self> {
        let explicit = markers::invocation(text);
        let mut message = explicit.clone().unwrap_or_else(|| normalize(text));
        if explicit.is_none() {
            let polite = POLITE.is_match(&message);
            if polite {
                message = POLITE
                    .replace(&message, "")
                    .trim_end_matches(['?', '？'])
                    .to_owned();
            }
            if message.ends_with(['?', '？'])
                || QUESTION.is_match(&message)
                || !(ACTION.is_match(&message)
                    || CREATE.is_match(&message)
                    || (polite && message.to_lowercase().starts_with("say ")))
            {
                return None;
            }
        }
        let worktree = WORKTREE.is_match(&message);
        let separate = STANDALONE.is_match(&message) || worktree;
        let mut prompt = normalize(&STANDALONE.replace(&WORKTREE.replace(&message, " "), " "));
        let mut schedule = Value::Null;
        if let Some((cadence, span)) = cadence::parse(&prompt, now) {
            schedule = cadence;
            prompt.replace_range(span, " ");
        }
        let limit = LIMIT
            .captures(&prompt)
            .and_then(|c| c.get(1).or_else(|| c.get(2))?.as_str().parse::<i64>().ok())
            .filter(|n| *n > 0);
        if limit.is_some() {
            prompt = LIMIT.replace(&prompt, " ").into_owned();
        }
        let stop = STOP
            .captures(&prompt)
            .and_then(|c| c.get(1).or_else(|| c.get(2)))
            .map_or("", |m| m.as_str())
            .trim()
            .trim_end_matches(['.', '!', '?'])
            .to_string();
        if !stop.is_empty() {
            prompt = STOP.replace(&prompt, " ").into_owned();
        }
        prompt = normalize(&CREATE.replace(&normalize(&prompt), " "));
        static LEADING: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^(?:please|and|then|to|e|poi|che|di|per|where|that|for|dove) ")
                .unwrap()
        });
        prompt = LEADING
            .replace(prompt.trim_matches([',', ' ']), "")
            .into_owned();
        if explicit.is_none()
            && !CREATE.is_match(&message)
            && (prompt.is_empty() || schedule.is_null())
        {
            return None;
        }
        Some(Self {
            message,
            prompt,
            schedule,
            limit,
            stop,
            worktree,
            mode: if separate { "standalone" } else { "heartbeat" },
        })
    }

    pub fn complete(&self) -> bool {
        !self.prompt.is_empty() && !self.schedule.is_null()
    }

    pub fn bounded(&self) -> bool {
        self.mode == "heartbeat"
            && self.schedule["everySeconds"]
                .as_i64()
                .is_some_and(|sec| sec < 60)
            && self.limit.is_some_and(|limit| limit <= 10)
    }

    pub fn generate(&self) -> bool {
        !self.message.is_empty()
            && !self.bounded()
            && (!self.complete()
                || self.prompt.encode_utf16().count() <= 80
                || self.prompt.split_whitespace().count() <= 10)
    }

    pub fn resolve(mut self, generated: &Value) -> Option<Value> {
        let local = self.complete();
        let confidence = generated["confidence"].as_f64().unwrap_or_default();
        let uncertain = generated["needsConfirmation"] == true;
        let generated_task = generated["taskPrompt"].as_str().unwrap_or("").trim();
        let enriched = generated["isAutomation"] == true
            && !generated_task.is_empty()
            && (confidence >= 0.75 || (!local && uncertain));
        if enriched {
            let cleaned = Self::parse(&format!("/automation {generated_task}"), Utc::now())?;
            self.prompt = cleaned.prompt;
            self.limit = generated["maxIterations"]
                .as_i64()
                .filter(|v| *v > 0)
                .or(cleaned.limit)
                .or(self.limit);
            if !local {
                self.schedule = generated["schedule"].clone();
                if self.schedule.is_null() {
                    self.schedule = json!({"type":"manual"});
                }
                if self.schedule["type"] == "manual"
                    && generated["missingFields"]
                        .as_array()
                        .is_some_and(|list| list.iter().any(|v| v == "schedule"))
                {
                    return None;
                }
                self.stop = generated["completionPolicy"]["stopWhen"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .into();
            }
        }
        if !self.complete() {
            return None;
        }
        self.mode = match generated["mode"].as_str() {
            Some("dedicated") => "dedicated",
            Some("standalone") => "standalone",
            _ => self.mode,
        };
        let generated_fast = !local
            && self.schedule["type"] == "interval"
            && self.schedule["everySeconds"]
                .as_i64()
                .is_some_and(|n| n < 60);
        let title = if enriched {
            generated["name"].as_str().filter(|t| !t.trim().is_empty())
        } else {
            None
        };
        Some(json!({
            "name":title.map(str::to_string).unwrap_or_else(||name(&self.prompt)),
            "prompt":self.prompt,"schedule":self.schedule,"mode":self.mode,
            "worktreeMode":if self.worktree {"worktree"} else {"auto"},
            "maxIterations":self.limit,"completionPolicy":{"stopWhen":self.stop},
            "uncertain":enriched && (uncertain || confidence < 0.75 || generated_fast),
            "review":enriched || self.mode != "heartbeat",
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_questions_and_code_are_normal_chat() {
        for text in [
            "What happens every minute?",
            "check for updates?",
            "tell me how cron works every day",
            "run every day",
            "cat /automation.log",
            "check this file",
        ] {
            assert!(Intent::parse(text, Utc::now()).is_none(), "{text}");
        }
    }

    #[test]
    fn schedule_and_stop_survive_generated_enrichment() {
        let intent = Intent::parse("Puoi controllare ogni giorno?", Utc::now());
        assert!(intent.is_none());
        let intent = Intent::parse(
            "Controlla il build ogni venerdì alle 15:45 per 4 volte finché passa",
            Utc::now(),
        )
        .unwrap();
        let result = intent.resolve(&json!({"isAutomation":true,"confidence":0.87,"taskPrompt":"Verifica la build","schedule":{"type":"manual"}})).unwrap();
        assert_eq!(
            result["schedule"],
            json!({"type":"weekly","dayOfWeek":5,"timeOfDay":"15:45"})
        );
        assert_eq!(result["completionPolicy"]["stopWhen"], "passa");
        assert_eq!(result["maxIterations"], 4);
        assert_eq!(result["prompt"], "Verifica la build");
    }
}
