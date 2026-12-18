use super::*;

#[test]
fn provider_native_import_round_trips_the_selected_cursor() {
    for provider in ["cursor", "omp", "droid", "opencode", "devinCloud"] {
        let cursor = resume_cursor(provider, "source-42").unwrap();
        assert_eq!(
            crate::provider_resume::session_id_from_cursor(provider, &cursor.to_string())
                .as_deref(),
            Some("source-42")
        );
    }
    for provider in ["codex", "claudeAgent", "claude"] {
        assert!(
            resume_cursor(provider, "id")
                .unwrap_err()
                .0
                .contains("project import")
        );
    }
    assert!(resume_cursor("unsupported", "id").is_err());
}

#[test]
fn invalid_session_paths_are_rejected_before_opening_a_workspace() {
    for id in [".", "..", "../other", "a\\b", "a\0b", &"a".repeat(513)] {
        let error = import_thread(&json!({"threadId":"unused", "externalId":id})).unwrap_err();
        assert!(error.0.contains("Invalid external session ID"));
    }
}

fn ms(value: &str) -> i64 {
    import_iso_to_ms(value).unwrap()
}

#[test]
fn imported_timestamps_are_distinct_and_ordered() {
    let rows = finalize_imported_timestamps(vec![
        (
            "user".into(),
            "a".into(),
            Some("2026-01-01T00:00:00Z".into()),
            "1".into(),
        ),
        (
            "assistant".into(),
            "b".into(),
            Some("2026-01-01T00:00:00Z".into()),
            "2".into(),
        ),
        ("user".into(), "c".into(), None, "3".into()),
        (
            "assistant".into(),
            "d".into(),
            Some("not-a-date".into()),
            "4".into(),
        ),
    ]);
    let times: Vec<i64> = rows
        .iter()
        .filter_map(|row| row.2.as_deref())
        .filter_map(import_iso_to_ms)
        .collect();
    assert_eq!(times.len(), 4);
    assert!(times.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(times[0], ms("2026-01-01T00:00:00Z"));
}

#[test]
fn increasing_source_times_are_kept() {
    let rows = finalize_imported_timestamps(vec![
        (
            "user".into(),
            "a".into(),
            Some("2026-01-01T00:00:00Z".into()),
            "1".into(),
        ),
        (
            "assistant".into(),
            "b".into(),
            Some("2026-01-01T00:00:01Z".into()),
            "2".into(),
        ),
    ]);
    assert_eq!(rows[0].2.as_deref(), Some("2026-01-01T00:00:00.000Z"));
    assert_eq!(rows[1].2.as_deref(), Some("2026-01-01T00:00:01.000Z"));
}
