use super::*;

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
