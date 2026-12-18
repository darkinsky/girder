//! fd-3 codec parity with `@deepseek-ai/dsh-code-runtime-python` (codecs only).

use std::process::Command;

use girder_core::code_runtime::{
    BootMessage, BootNamespace, ChildToHost, DoneError, DoneErrorKind, DoneValueCheck,
    ErrorClassDescriptor, PROTOCOL_FD, ReplyMessage, WIRE_FRAME_FIELDS, boot_message_json,
    check_done_value, encode_json_plain, has_non_lossless_number, has_unsafe_integer_token,
    log_truncation_marker, parse_code_json, reply_message_json, validate_child_frame,
};

#[test]
fn protocol_constants_match_the_published_package() {
    assert_eq!(PROTOCOL_FD, 3);
    assert_eq!(
        log_truncation_marker(12),
        "[dsh-code-runtime-python] log capture truncated at 12 bytes"
    );
    let frames: Vec<_> = WIRE_FRAME_FIELDS
        .iter()
        .map(|fields| (fields.frame, fields.required, fields.optional))
        .collect();
    assert_eq!(
        frames,
        vec![
            (
                "BootMessage",
                &[
                    "addressSpaceBytes",
                    "cpuSeconds",
                    "maxLogBytes",
                    "maxValueBytes",
                    "namespaces",
                    "type",
                ][..],
                &[][..],
            ),
            ("Namespace", &["global", "names"][..], &["errorClass"][..]),
            ("RunMessage", &["program", "type"][..], &[][..]),
            ("BootAckMessage", &["type"][..], &[][..]),
            (
                "CallMessage",
                &["args", "global", "id", "name", "type"][..],
                &[][..],
            ),
            ("LogMessage", &["text", "type"][..], &["truncated"][..]),
            ("DoneErrorField", &["kind", "message"][..], &[][..]),
            ("DoneMessage", &["type"][..], &["error", "value"][..]),
            ("ErrorClass", &["memberNameProperty", "name"][..], &[][..],),
            ("ReplyOk", &["id", "ok", "type", "value"][..], &[][..]),
            ("ReplyErr", &["id", "message", "ok", "type"][..], &[][..]),
        ]
    );
}

#[test]
fn check_done_value_agrees_with_encode_json_plain() {
    let samples = [
        "null",
        "true",
        "false",
        "0",
        "1",
        r#""hi""#,
        "[1,2,3]",
        r#"{"b":1,"a":2}"#,
        "1152921504606846976",
        "1e21",
        "1e308",
        "0.1",
        r#""a\"b\\c\n\t\u0001\u0000""#,
    ];
    for sample in samples {
        let value = parse_code_json(sample).unwrap_or_else(|error| panic!("{sample}: {error:?}"));
        let encoded = encode_json_plain(&value);
        match check_done_value(&value, 1_000_000) {
            DoneValueCheck::Ok { bytes } => assert_eq!(bytes, encoded.len() as u64, "{encoded}"),
            other => panic!("{sample} classified as {other:?}, encoded {encoded}"),
        }
        assert_eq!(
            check_done_value(&value, encoded.len() as u64),
            DoneValueCheck::Ok {
                bytes: encoded.len() as u64
            }
        );
        if encoded.len() > 1 {
            assert_eq!(
                check_done_value(&value, (encoded.len() as u64) - 1),
                DoneValueCheck::OverBudget
            );
        }
    }
    assert_eq!(
        encode_json_plain(&parse_code_json("1e21").unwrap()),
        "1000000000000000000000"
    );
    assert_eq!(
        encode_json_plain(&parse_code_json("1152921504606847000").unwrap()),
        "1152921504606846976"
    );
}

#[test]
fn over_budget_wins_over_a_non_lossless_number() {
    let infinite = parse_code_json("[1e400]").unwrap();
    assert_eq!(encode_json_plain(&infinite), "[Infinity]");
    assert!(has_non_lossless_number(&infinite));
    assert_eq!(
        check_done_value(&infinite, 100),
        DoneValueCheck::NonLossless
    );
    assert_eq!(check_done_value(&infinite, 5), DoneValueCheck::OverBudget);
    let negative_zero = parse_code_json("[-0]").unwrap();
    assert_eq!(encode_json_plain(&negative_zero), "[0]");
    assert_eq!(
        check_done_value(&negative_zero, 10),
        DoneValueCheck::NonLossless
    );
    assert!(has_non_lossless_number(
        &parse_code_json(r#"{"n":-0.0}"#).unwrap()
    ));
    assert!(!has_unsafe_integer_token("9007199254740992"));
    assert!(has_unsafe_integer_token("9007199254740993"));
    assert!(!has_unsafe_integer_token(r#""9007199254740993""#));
    assert!(has_unsafe_integer_token(r#""foo\\" 9007199254740993"#));
}

#[test]
fn validate_child_frame_rebuilds_hostile_messages() {
    let boot = validate_child_frame(&parse_code_json(r#"{"type":"boot-ack","extra":1}"#).unwrap())
        .unwrap();
    assert_eq!(boot, ChildToHost::BootAck);
    assert_eq!(boot.to_json(), r#"{"type":"boot-ack"}"#);

    let log = validate_child_frame(
        &parse_code_json(r#"{"type":"log","text":"hi","truncated":true,"junk":1}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(
        log,
        ChildToHost::Log {
            text: "hi".to_owned(),
            truncated: true,
        }
    );
    assert_eq!(
        log.to_json(),
        r#"{"type":"log","text":"hi","truncated":true}"#
    );
    let plain = validate_child_frame(
        &parse_code_json(r#"{"type":"log","text":"hi","truncated":false}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(plain.to_json(), r#"{"type":"log","text":"hi"}"#);
    assert!(
        validate_child_frame(&parse_code_json(r#"{"type":"log","text":1}"#).unwrap()).is_none()
    );

    let call = validate_child_frame(
        &parse_code_json(
            r#"{"type":"call","id":1,"global":"tools","name":"echo","args":[1],"junk":true}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        call.to_json(),
        r#"{"type":"call","id":1,"global":"tools","name":"echo","args":[1]}"#
    );
    assert!(
        validate_child_frame(
            &parse_code_json(r#"{"type":"call","id":1,"global":"tools","name":"echo"}"#).unwrap()
        )
        .is_none()
    );
    assert!(
        validate_child_frame(
            &parse_code_json(r#"{"type":"call","id":-0,"global":"tools","name":"echo","args":1}"#,)
                .unwrap()
        )
        .is_none()
    );
    assert!(
        validate_child_frame(
            &parse_code_json(
                r#"{"type":"call","id":1e400,"global":"tools","name":"echo","args":1}"#,
            )
            .unwrap()
        )
        .is_none()
    );
    assert!(
        validate_child_frame(
            &parse_code_json(
                r#"{"type":"call","id":1,"global":"tools","name":"echo","args":[1e400]}"#,
            )
            .unwrap()
        )
        .is_none()
    );

    let done = validate_child_frame(
        &parse_code_json(
            r#"{"type":"done","value":1,"error":{"kind":"exception","message":"boom","x":1},"junk":2}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        done,
        ChildToHost::Done {
            value: Some(parse_code_json("1").unwrap()),
            error: Some(DoneError {
                kind: DoneErrorKind::Exception,
                message: "boom".to_owned(),
            }),
        }
    );
    assert_eq!(
        done.to_json(),
        r#"{"type":"done","value":1,"error":{"kind":"exception","message":"boom"}}"#
    );
    assert_eq!(
        validate_child_frame(&parse_code_json(r#"{"type":"done"}"#).unwrap())
            .unwrap()
            .to_json(),
        r#"{"type":"done"}"#
    );
    assert!(
        validate_child_frame(
            &parse_code_json(r#"{"type":"done","error":{"kind":"timeout","message":"x"}}"#)
                .unwrap()
        )
        .is_none()
    );
    assert!(validate_child_frame(&parse_code_json("null").unwrap()).is_none());
    assert!(validate_child_frame(&parse_code_json(r#"{"type":"reply"}"#).unwrap()).is_none());
}

#[test]
fn boot_and_reply_frames_use_javascript_number_spelling() {
    let boot = boot_message_json(&BootMessage {
        cpu_seconds: 1.5,
        address_space_bytes: 1e21,
        max_log_bytes: 4.0,
        max_value_bytes: 8.0,
        namespaces: vec![BootNamespace {
            global: "tools".to_owned(),
            names: vec!["echo".to_owned()],
            error_class: Some(ErrorClassDescriptor {
                name: "ToolError".to_owned(),
                member_name_property: "tool".to_owned(),
            }),
        }],
    });
    assert!(boot.contains("\"type\":\"boot\""));
    assert!(boot.contains("\"addressSpaceBytes\":1e+21"));
    assert!(boot.contains("\"memberNameProperty\":\"tool\""));
    let reply = reply_message_json(&ReplyMessage::Ok {
        id: 1.0,
        value: parse_code_json("1152921504606846976").unwrap(),
    });
    assert!(reply.contains("\"id\":1"));
    assert!(reply.contains("1152921504606847000"));
    let failure = reply_message_json(&ReplyMessage::Err {
        id: 2.0,
        message: "nope".to_owned(),
    });
    assert_eq!(
        failure,
        r#"{"type":"reply","id":2,"ok":false,"message":"nope"}"#
    );
}

#[test]
fn node_oracle_matches_the_upstream_protocol_module() {
    let Some(node) = node_bin() else {
        eprintln!("skipping python protocol oracle: node is not installed");
        return;
    };
    let protocol = "/data/workspace/github/deepseek-harness/packages/code-runtime/code-runtime-python/lib/types/protocol.js";
    if !std::path::Path::new(protocol).exists() {
        eprintln!("skipping python protocol oracle: upstream protocol.js is absent");
        return;
    }
    let script = format!(
        r#"
import * as protocol from {protocol:?};
const samples = process.argv.slice(1);
const out = [];
for (const text of samples) {{
  const value = JSON.parse(text);
  out.push({{
    enc: protocol.encodeJsonPlain(value),
    check: protocol.checkDoneValue(value, 1000000),
    non: protocol.hasNonLosslessNumber(value),
    unsafe: protocol.hasUnsafeIntegerToken(text),
  }});
}}
out.push({{
  marker: protocol.logTruncationMarker(12),
  fields: protocol.WIRE_FRAME_FIELDS,
  string: String(2 ** 60),
  scientific: String(1e21),
  big: protocol.encodeJsonPlain(1e308),
}});
process.stdout.write(JSON.stringify(out));
"#
    );
    let samples = [
        "null",
        "true",
        "0",
        "-0",
        "1",
        "-1",
        "10",
        "0.1",
        "0.3",
        "1.1",
        "1e-7",
        "1e-6",
        "1e20",
        "1e21",
        "1e308",
        "5e-324",
        "1.0000000000000002",
        "3.141592653589793",
        "1152921504606846976",
        "9007199254740992",
        "9007199254740993",
        r#"{"b":1,"a":2}"#,
        "[1e400]",
    ];
    let output = Command::new(node)
        .arg("--input-type=module")
        .arg("-e")
        .arg(&script)
        .args(samples)
        .env("NODE_NO_WARNINGS", "1")
        .output()
        .expect("node");
    assert!(
        output.status.success(),
        "oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("oracle json");
    let rows = report.as_array().expect("rows");
    for (index, sample) in samples.iter().enumerate() {
        let row = &rows[index];
        let value = parse_code_json(sample).unwrap();
        assert_eq!(
            encode_json_plain(&value),
            row["enc"].as_str().unwrap(),
            "{sample}"
        );
        assert_eq!(
            has_non_lossless_number(&value),
            row["non"].as_bool().unwrap(),
            "{sample}"
        );
        assert_eq!(
            has_unsafe_integer_token(sample),
            row["unsafe"].as_bool().unwrap(),
            "{sample}"
        );
        let check = &row["check"];
        let ours = check_done_value(&value, 1_000_000);
        if check["ok"].as_bool() == Some(true) {
            assert_eq!(
                ours,
                DoneValueCheck::Ok {
                    bytes: check["bytes"].as_u64().unwrap()
                },
                "{sample}"
            );
        } else if check["reason"].as_str() == Some("over-budget") {
            assert_eq!(ours, DoneValueCheck::OverBudget, "{sample}");
        } else {
            assert_eq!(ours, DoneValueCheck::NonLossless, "{sample}");
        }
    }
    let tail = rows.last().unwrap();
    assert_eq!(tail["marker"].as_str().unwrap(), log_truncation_marker(12));
    assert_eq!(tail["string"].as_str().unwrap(), "1152921504606847000");
    assert_eq!(tail["scientific"].as_str().unwrap(), "1e+21");
    let big = parse_code_json("1e308").unwrap();
    assert_eq!(encode_json_plain(&big), tail["big"].as_str().unwrap());
    let fields = &tail["fields"];
    for entry in WIRE_FRAME_FIELDS {
        let remote = &fields[entry.frame];
        let required: Vec<_> = remote["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        let optional: Vec<_> = remote["optional"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        assert_eq!(required, entry.required, "{}", entry.frame);
        assert_eq!(optional, entry.optional, "{}", entry.frame);
    }
}

fn node_bin() -> Option<&'static str> {
    Command::new("node")
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|_| "node")
}
