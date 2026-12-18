//! Reassess persisted Claude cache evidence without refreshing its lifetime.
//! Both the server and the desktop meter supply timestamps in Unix milliseconds.

pub struct Observation<'a> {
    pub state: &'a str,
    pub observed_at: Option<i64>,
    pub last_response_at: Option<i64>,
    pub cache_reference_at: Option<i64>,
    pub ttl_seconds: Option<f64>,
    pub partial_ttl_seconds: Option<f64>,
}

pub struct Assessment<'a> {
    pub state: &'a str,
    pub idle_seconds: Option<i64>,
}

impl<'a> Observation<'a> {
    pub fn assess(self, now_ms: i64) -> Assessment<'a> {
        let unknown = Assessment {
            state: "unknown",
            idle_seconds: None,
        };
        let Some(observed) = self.observed_at else {
            return unknown;
        };
        let reference = self.cache_reference_at.or(self.last_response_at);
        if now_ms < observed
            || self.last_response_at.is_some_and(|last| last > observed)
            || reference.is_some_and(|at| at > self.last_response_at.unwrap_or(observed))
        {
            return unknown;
        }

        // Idle time controls review eligibility. Cache age can be longer when
        // a response did not refresh the cached prefix.
        let elapsed = |at: i64| now_ms.saturating_sub(at) / 1_000;
        let state = if self.state == "likely-expired" {
            "likely-expired"
        } else if let (Some(at), Some(ttl)) = (reference, self.ttl_seconds) {
            let age = elapsed(at) as f64;
            if age >= ttl {
                "likely-expired"
            } else if self
                .partial_ttl_seconds
                .is_some_and(|partial| age >= partial)
            {
                "unknown"
            } else {
                "likely-warm"
            }
        } else if now_ms == observed {
            self.state
        } else {
            "unknown"
        };

        Assessment {
            state,
            idle_seconds: self.last_response_at.map(elapsed),
        }
    }
}
