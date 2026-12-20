use chrono::{Duration, TimeZone, Utc};

use super::{next_run, next_run_at};

#[test]
fn next_run_uses_timezone_and_anchor() {
    let day = (Utc::now() + Duration::days(30)).date_naive();
    let anchor = Utc.from_utc_datetime(&day.and_hms_opt(0, 0, 0).unwrap());
    let next = next_run(Some("@daily"), "UTC", anchor).unwrap();
    assert_eq!(next, anchor + Duration::hours(3));
    let tokyo = next_run(Some("@daily"), "Asia/Tokyo", anchor).unwrap();
    assert_eq!(tokyo, anchor + Duration::hours(18));
    assert!(next_run(None, "UTC", anchor).is_none());
    assert!(next_run(Some(""), "UTC", anchor).is_none());
}

#[test]
fn next_run_never_points_into_the_past() {
    let anchor = Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap();
    let hour = Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
    for (now, expected) in [
        (hour - Duration::milliseconds(1), hour),
        (hour, hour + Duration::hours(1)),
        (hour + Duration::milliseconds(1), hour + Duration::hours(1)),
    ] {
        assert_eq!(
            next_run_at(Some("@hourly"), "UTC", anchor, now),
            Some(expected)
        );
    }
}
