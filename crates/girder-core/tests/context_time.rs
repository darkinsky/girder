//! Durable time-context readings. Upstream `packages/context/time-context`.

use girder_core::MessageId;
use girder_core::context::time::{
    BrowserZone, DEFAULT_REFRESH_INTERVAL_MS, TimeContextState, derive_browser_zone,
    format_duration, injection_due, render_browser_zone, render_reading,
};
use girder_core::session::message::{Message, MessageSource, Role};

fn user_with_zone(zone: Option<&str>) -> Message {
    Message::new(
        MessageId::new("m1").expect("id"),
        Role::User,
        MessageSource::User {
            form: None,
            rpc_id: None,
            client_time_zone: zone.map(str::to_owned),
        },
        vec![girder_core::ContentBlock::Text {
            text: "hello".to_owned(),
        }],
    )
}

#[test]
fn default_refresh_interval_is_ten_minutes() {
    assert_eq!(DEFAULT_REFRESH_INTERVAL_MS, 600_000);
}

#[test]
fn mixed_and_missing_zones_ask_the_user_to_clarify() {
    let mixed = render_browser_zone(&BrowserZone::Mixed(vec![
        "Asia/Shanghai".to_owned(),
        "UTC".to_owned(),
    ]));
    assert!(mixed.contains("Ask the user to clarify"), "{mixed}");
    let missing = render_browser_zone(&BrowserZone::Missing);
    assert!(missing.contains("Ask the user to clarify"), "{missing}");
    let resolved = render_browser_zone(&BrowserZone::Resolved("UTC".to_owned()));
    assert!(
        resolved.contains("Interpret otherwise-unqualified"),
        "{resolved}"
    );
}

#[test]
fn derive_browser_zone_detects_mixed_reports() {
    let zone = derive_browser_zone(
        &["UTC".to_owned()],
        &[user_with_zone(Some("Asia/Shanghai"))],
    );
    match zone {
        BrowserZone::Mixed(zones) => {
            assert!(zones.contains(&"UTC".to_owned()));
            assert!(zones.contains(&"Asia/Shanghai".to_owned()));
        }
        other => panic!("expected mixed, got {other:?}"),
    }
}

#[test]
fn injection_respects_the_refresh_interval() {
    let state = TimeContextState {
        last_injection_time: Some(1_000),
        ..TimeContextState::default()
    };
    assert!(!injection_due(
        &state,
        1_000 + 599_999,
        DEFAULT_REFRESH_INTERVAL_MS
    ));
    assert!(injection_due(
        &state,
        1_000 + 600_000,
        DEFAULT_REFRESH_INTERVAL_MS
    ));
    assert!(injection_due(&state, 1_001, 0));
}

#[test]
fn a_reading_is_three_lines_with_elapsed_time() {
    let text = render_reading(
        1_700_000_000_000,
        2,
        1,
        Some(1_700_000_000_000 - 5_000),
        "UTC",
        &BrowserZone::Missing,
    );
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(lines[0].contains("Time sampled while preparing turn 2, step 1"));
    assert!(lines[1].contains("Ask the user to clarify"));
    assert!(lines[2].contains("5s"));
    assert_eq!(format_duration(5_000), "5s");
}

#[test]
fn time_and_tmux_projections_use_event_timestamps_instead_of_sequence() {
    use girder_core::MessageId;
    use girder_core::context::time::{fold_state, fold_state_json};
    use girder_core::context::tmux::{fold_state_json as fold_tmux, tmux_message};
    use girder_core::session::SessionEvent;
    use girder_core::session::projection_setup::{assemble, project_with_times};

    let user = SessionEvent::UserMessage {
        message: user_with_zone(Some("UTC")),
    };
    let injection = SessionEvent::UserMessage {
        message: girder_core::context::time::time_message(
            MessageId::new("t1").expect("id"),
            "Time sampled while preparing turn 1, step 1: x".to_owned(),
        ),
    };
    let tmux = SessionEvent::UserMessage {
        message: tmux_message(
            MessageId::new("m1").expect("id"),
            "tmux location (turn 1):\nsession demo, window 0 \"main\", pane 0 %1\nwindow active=1, pane active=1, layout abcd".to_owned(),
        ),
    };
    let events = vec![SessionEvent::TurnStart { turn: 1 }, user, injection, tmux];
    let times = vec![
        Some(1_700_000_000_000),
        Some(1_700_000_000_100),
        Some(1_700_000_000_200),
        Some(1_700_000_000_300),
    ];
    let folded = fold_state(&events, &times);
    assert_eq!(folded.last_message_time, Some(1_700_000_000_300));
    assert_eq!(folded.last_injection_time, Some(1_700_000_000_200));
    let json = fold_state_json(&events, &times);
    assert_eq!(json["lastMessageTime"], 1_700_000_000_300_u64);
    assert_ne!(json["lastMessageTime"], 4);
    let tmux_json = fold_tmux(&events, &times);
    assert_eq!(tmux_json["time"], 1_700_000_000_300_u64);
    assert_ne!(tmux_json["time"], 4);

    let registry = assemble().expect("assembled");
    let projected = project_with_times(&registry, &events, &times);
    assert_eq!(
        projected.values["timeContext"]["lastInjectionTime"],
        1_700_000_000_200_u64
    );
    assert_eq!(
        projected.values["tmuxContext"]["time"],
        1_700_000_000_300_u64
    );
}
