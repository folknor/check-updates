use check_updates_core::global::{GlobalCheck, Verdict};

#[test]
fn global_json_distinguishes_skipped_checks_from_failures() {
    let reason = "test reason";
    for (verdict, status, check_failed) in [
        (Verdict::NotChecked { reason }, "not_checked", false),
        (Verdict::unknown(reason), "unknown", true),
    ] {
        let json = serde_json::to_value(GlobalCheck {
            package: "test",
            verdict,
        })
        .expect("global verdict serializes");

        assert_eq!(json["verdict"]["status"], status);
        assert_eq!(json["verdict"]["reason"], reason);
        assert_eq!(json["check_failed"], check_failed);
        assert_eq!(json["has_update"], false);
    }
}
