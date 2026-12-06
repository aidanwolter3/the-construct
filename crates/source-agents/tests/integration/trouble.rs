//! Trouble only the owner can fix (decision `agents-sandbox-trouble`): a
//! sandbox whose Claude sign-in is refused is said once, holds its
//! schedules, and clears when a run gets through.

use std::time::Duration;

use axum::http::StatusCode;
use pod_core::tz::jiff::{Timestamp, ToSpan};
use serde_json::json;
use source_agents::{db, schedules};

use crate::notify::notifications;
use crate::runner::{agents_layout, call, signed_in, until, workspace};

#[tokio::test]
async fn a_refused_sign_in_is_said_once_and_holds_the_schedules_there() {
    let (pod, fake, _) = signed_in().await;
    let app = agents_layout(&pod).await;
    let now = Timestamp::now().as_millisecond();
    let before =
        workspace(&pod, &app).await["entities"]["agents://runner/status"]["needs_you_count"]
            .clone();
    // Two scheduled runs stop at their first turn: Claude's sign-in there
    // was refused.
    for (id, ago) in [("run_a", 60), ("run_b", 30)] {
        let at = now - ago * 60_000;
        fake.run(
            id,
            json!({"state": "parked", "workspace": "side-repo", "sprite": "box-9",
                "queue_reason": null, "queued_at": at, "started_at": at, "updated_at": at,
                "needs_you": {"reason": "stopped",
                    "text": "The turn failed: authentication_failed"},
                "error": "authentication_failed"}),
        );
    }
    until("the banner shows", || async {
        let ws = workspace(&pod, &app).await;
        ws["entities"]["agents://runner/status"]["trouble_count"] == 2
    })
    .await;
    let ws = workspace(&pod, &app).await;
    let st = &ws["entities"]["agents://runner/status"];
    assert_eq!(st["trouble_text"], "Claude isn't signed in on box-9");
    assert_eq!(st["trouble_count"], 2);
    assert_eq!(
        st["needs_you_count"], before,
        "answering them wouldn't help: {st}"
    );
    assert!(
        st["trouble_steps"]
            .as_str()
            .unwrap()
            .contains("sprite console -s box-9"),
        "{st}"
    );

    // A time due there is held, not sent; one warning says why.
    let (s, b) = call(
        &pod,
        "POST",
        "/v1/agents/schedules/create",
        Some("phone"),
        Some(
            json!({"name": "tidy", "cron": "* * * * *", "timezone": "UTC",
            "workspace": "side-repo", "prompt": "Tidy the docs.", "enabled": false}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let mut sc = db::schedule(pod.store(), "tidy").unwrap().unwrap();
    sc.looked_until = Timestamp::now()
        .checked_sub(90.seconds())
        .unwrap()
        .as_millisecond();
    sc.enabled = true;
    assert!(db::put_schedule(pod.store(), &sc).unwrap());
    until("held", || async {
        db::last_occurrence(pod.store(), &sc.id)
            .unwrap()
            .is_some_and(|o| o.state == db::OCC_HELD)
    })
    .await;
    assert!(fake.sent("start_run").is_empty());
    until("told once", || async {
        notifications(&pod)
            .await
            .iter()
            .any(|n| n["title"] == "Claude isn't signed in on box-9")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let n = notifications(&pod).await;
    assert_eq!(
        n.iter()
            .filter(|n| n["title"] == "Claude isn't signed in on box-9")
            .count(),
        1
    );
    assert!(
        !n.iter()
            .any(|n| n["title"].as_str().unwrap().starts_with("Needs you")),
        "no per-run notice: {n:#?}"
    );
    // The timer finds it again every pass but hands it on only once (each
    // hand-on looks up the warning's owner across every layout).
    let runner = db::runner(pod.store()).unwrap().unwrap();
    let clients = source_agents::cap::Clients::new(true);
    for _ in 0..2 {
        let pass = schedules::tick(
            &pod,
            &clients,
            Some(&runner),
            Timestamp::now().as_millisecond(),
        )
        .await;
        assert!(
            !pass
                .notices
                .iter()
                .any(|n| matches!(n, schedules::Notice::Trouble { .. })),
            "handed on again: {:?}",
            pass.notices.len()
        );
    }
    let ws = workspace(&pod, &app).await;
    assert_eq!(
        ws["entities"]["agents://schedules/tidy"]["last_status_text"],
        "Held"
    );

    // A run that gets through clears it.
    fake.run(
        "run_c",
        json!({"state": "ended", "end_reason": "reported", "workspace": "side-repo",
            "queue_reason": null, "queued_at": now, "started_at": now, "updated_at": now,
            "ended_at": now, "outcome": {"state": "done"}}),
    );
    until("cleared", || async {
        let ws = workspace(&pod, &app).await;
        ws["entities"]["agents://runner/status"]["trouble"] == false
    })
    .await;
}
