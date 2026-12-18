//! Service-definition parity with `@deepseek-ai/dsh-code-runtime`, plus the lossless JSON and
//! worker-wire helpers the backends share.

use std::collections::HashSet;

use girder_core::code_runtime::{
    AbortSignal, CodeBindingErrorClass, CodeBindingNamespace, CodeJsonValue, CodeRunFailureKind,
    CodeRunRequest, DUNDER_MEMBER, PORTABLE_RESERVED_WORDS, RESERVED_BINDING_GLOBALS,
    RESERVED_ERROR_MEMBERS, WorkerThreadCodeRuntime, WorkerThreadConfig, WorkerToHost, binding_fn,
    decode_worker_json, encode_json_plain, encode_worker_json, has_unsafe_integer_token,
    is_dunder_member, json_string_bytes_up_to, json_value_bytes_up_to, parse_code_json,
    parse_worker_message, truncate_json_string_bytes, validate_bindings,
};

#[test]
fn reserved_sets_match_the_upstream_lists() {
    assert_eq!(
        RESERVED_BINDING_GLOBALS,
        [
            "console",
            "__dsh_main__",
            "__builtins__",
            "__name__",
            "__debug__"
        ]
    );
    assert_eq!(
        RESERVED_ERROR_MEMBERS,
        [
            "name",
            "message",
            "stack",
            "args",
            "with_traceback",
            "add_note"
        ]
    );
    assert_eq!(DUNDER_MEMBER, r"^__.+__$");
    assert_eq!(PORTABLE_RESERVED_WORDS.len(), 71);
    for word in [
        "await",
        "class",
        "let",
        "arguments",
        "eval",
        "False",
        "None",
        "True",
        "lambda",
        "match",
        "type",
        "_",
        "async",
        "nonlocal",
    ] {
        assert!(
            PORTABLE_RESERVED_WORDS.contains(&word),
            "{word} is a portable reserved word"
        );
    }
    assert!(!PORTABLE_RESERVED_WORDS.contains(&"console"));
    assert!(!PORTABLE_RESERVED_WORDS.contains(&"tool"));
    assert_eq!(
        PORTABLE_RESERVED_WORDS
            .iter()
            .copied()
            .collect::<HashSet<_>>()
            .len(),
        PORTABLE_RESERVED_WORDS.len(),
        "reserved words are unique"
    );
}

#[test]
fn dunder_member_matches_the_upstream_regular_expression() {
    assert!(is_dunder_member("__a__"));
    assert!(is_dunder_member("__debug__"));
    assert!(is_dunder_member("_____"));
    assert!(!is_dunder_member("____"));
    assert!(!is_dunder_member("__"));
    assert!(!is_dunder_member("__a"));
    assert!(!is_dunder_member("a__"));
    assert!(!is_dunder_member("name"));
    assert!(!is_dunder_member("__\n__"));
}

#[test]
fn binding_validation_uses_the_worker_thread_messages() {
    let ok = CodeBindingNamespace {
        global: "tools".to_owned(),
        functions: vec![(
            "echo".to_owned(),
            binding_fn(|args| async move { Ok(args) }),
        )],
        error_class: Some(CodeBindingErrorClass {
            name: "ToolError".to_owned(),
            member_name_property: "tool".to_owned(),
        }),
    };
    assert!(validate_bindings(&[ok]).is_ok());

    let cases = [
        (
            namespace("lambda", None),
            r#"binding global "lambda" is not a usable identifier"#,
        ),
        (
            namespace("$tools", None),
            r#"binding global "$tools" is not a usable identifier"#,
        ),
        (
            namespace("console", None),
            r#"reserved binding global "console""#,
        ),
        (
            namespace("__debug__", None),
            r#"reserved binding global "__debug__""#,
        ),
    ];
    for (namespace, needle) in cases {
        let error = validate_bindings(&[namespace]).expect_err("rejected");
        assert!(
            error.message.contains(needle),
            "{} should contain {needle}",
            error.message
        );
        assert!(error.message.starts_with("dsh-code-runtime-worker-thread:"));
    }

    let duplicate = validate_bindings(&[namespace("tools", None), namespace("tools", None)])
        .expect_err("duplicate");
    assert!(
        duplicate
            .message
            .contains(r#"duplicate binding global "tools""#)
    );

    let bad_member = CodeBindingNamespace {
        global: "tools".to_owned(),
        functions: Vec::new(),
        error_class: Some(CodeBindingErrorClass {
            name: "ToolError".to_owned(),
            member_name_property: "__member__".to_owned(),
        }),
    };
    let error = validate_bindings(&[bad_member]).expect_err("dunder member");
    assert!(error.message.contains("is not usable"));

    let reserved_member = CodeBindingNamespace {
        global: "tools".to_owned(),
        functions: Vec::new(),
        error_class: Some(CodeBindingErrorClass {
            name: "ToolError".to_owned(),
            member_name_property: "with_traceback".to_owned(),
        }),
    };
    assert!(validate_bindings(&[reserved_member]).is_err());

    let clashing_class = CodeBindingNamespace {
        global: "tools".to_owned(),
        functions: Vec::new(),
        error_class: Some(CodeBindingErrorClass {
            name: "tools".to_owned(),
            member_name_property: "tool".to_owned(),
        }),
    };
    let error = validate_bindings(&[clashing_class]).expect_err("clash");
    assert!(
        error
            .message
            .contains(r#"duplicate injected global "tools""#)
    );
}

#[test]
fn config_defaults_and_rejections_match_the_schema() {
    let defaults = WorkerThreadConfig::default();
    assert_eq!(defaults.compute_ms, 60_000.0);
    assert_eq!(defaults.max_wall_ms, 600_000.0);
    assert_eq!(defaults.max_output_bytes, 67_108_864.0);
    assert_eq!(defaults.max_old_generation_size_mb, 512.0);
    assert!(WorkerThreadCodeRuntime::new(defaults).is_ok());

    let mut zero = WorkerThreadConfig::default();
    zero.max_output_bytes = 0.0;
    let error = WorkerThreadCodeRuntime::new(zero).expect_err("zero");
    assert!(
        error
            .message
            .contains("config.maxOutputBytes must be a positive number, got 0")
    );

    let mut tiny = WorkerThreadConfig::default();
    tiny.max_output_bytes = 3.0;
    let error = WorkerThreadCodeRuntime::new(tiny).expect_err("below minimum");
    assert!(error.message.contains("at least 4, got 3"));

    let mut huge_wall = WorkerThreadConfig::default();
    huge_wall.max_wall_ms = 2_147_483_648.0;
    let error = WorkerThreadCodeRuntime::new(huge_wall).expect_err("wall");
    assert!(error.message.contains("at most 2147483647"));
}

#[tokio::test]
async fn contract_misuse_rejects_and_an_already_aborted_signal_is_a_result() {
    let runtime = WorkerThreadCodeRuntime::with_defaults();
    let bad = CodeRunRequest::new("return 1;", vec![namespace("class", None)]);
    let error = runtime.run(bad).await.expect_err("reserved word");
    assert!(error.message.contains("not a usable identifier"));

    let signal = AbortSignal::aborted("stop-early");
    let mut request = CodeRunRequest::new("return 1;", vec![namespace("tools", None)]);
    request.signal = Some(signal);
    let result = runtime.run(request).await.expect("abort is a result");
    let failure = result.error.expect("abort");
    assert_eq!(failure.kind, CodeRunFailureKind::Abort);
    assert_eq!(failure.message, "stop-early");
    assert!(result.value.is_none());
    assert!(result.logs.is_empty());

    runtime.dispose().await;
    let again = runtime
        .run(CodeRunRequest::new("return 1;", Vec::new()))
        .await
        .expect_err("disposed");
    assert!(again.message.contains("run() after disposal"));
}

#[test]
fn encode_json_plain_is_big_int_exact_for_unsafe_integers() {
    let exact = parse_code_json("1152921504606846976").unwrap();
    assert_eq!(encode_json_plain(&exact), "1152921504606846976");
    let rounded_spelling = parse_code_json("1152921504606847000").unwrap();
    assert_eq!(encode_json_plain(&rounded_spelling), "1152921504606846976");
    assert_eq!(
        encode_json_plain(&parse_code_json("1e21").unwrap()),
        "1000000000000000000000"
    );
    assert_eq!(
        encode_json_plain(&parse_code_json("9007199254740993").unwrap()),
        "9007199254740992"
    );
    assert_eq!(encode_json_plain(&parse_code_json("-0").unwrap()), "0");
    assert!(
        parse_code_json("-0")
            .unwrap()
            .as_f64()
            .unwrap()
            .is_sign_negative()
    );
    let nested = parse_code_json(r#"{"b":[true,null,{"q":"x"}],"a":"a\"b\\c"}"#).unwrap();
    assert_eq!(
        encode_json_plain(&nested),
        r#"{"b":[true,null,{"q":"x"}],"a":"a\"b\\c"}"#
    );
    let escaped = parse_code_json(r#""a\"b\\c\n\t\u0001\u0000""#).unwrap();
    assert_eq!(
        encode_json_plain(&escaped),
        "\"a\\\"b\\\\c\\n\\t\\u0001\\u0000\""
    );
    assert_eq!(
        json_string_bytes_up_to(escaped.as_str().unwrap(), 10_000),
        Some(encode_json_plain(&escaped).len() as u64)
    );
}

#[test]
fn unsafe_integer_tokens_follow_the_double_round_trip() {
    assert!(!has_unsafe_integer_token("9007199254740991"));
    assert!(!has_unsafe_integer_token("9007199254740992"));
    assert!(has_unsafe_integer_token("9007199254740993"));
    assert!(has_unsafe_integer_token("-9007199254740993"));
    assert!(has_unsafe_integer_token("0009007199254740993"));
    assert!(!has_unsafe_integer_token("-0"));
    assert!(!has_unsafe_integer_token("1e21"));
    assert!(!has_unsafe_integer_token("9007199254740993.5"));
    assert!(!has_unsafe_integer_token(r#"{"a":"9007199254740993"}"#));
    assert!(has_unsafe_integer_token(r#"{"a":9007199254740993}"#));
    assert!(has_unsafe_integer_token(&"1".repeat(400)));
    assert!(!has_unsafe_integer_token("1152921504606846976"));
}

#[test]
fn string_meter_and_prefix_match_json_stringify_width() {
    let text = "hello\n\"world\"\u{1}😀";
    let literal_len = encode_json_plain(&CodeJsonValue::string(text)).len() as u64;
    assert_eq!(json_string_bytes_up_to(text, 10_000), Some(literal_len));
    assert_eq!(json_string_bytes_up_to(text, 4), None);
    let prefix = truncate_json_string_bytes(text, 8);
    let prefix_len = encode_json_plain(&CodeJsonValue::string(&prefix)).len();
    assert!(prefix_len <= 8);
    assert!(prefix.len() < text.len());
}

#[test]
fn worker_wire_round_trips_and_rejects_hostile_tokens() {
    let value = parse_code_json(r#"{"b":1,"a":[true,null,"x"]}"#).unwrap();
    let wire = encode_worker_json(&value);
    let decoded = decode_worker_json(&wire).expect("wire");
    assert_eq!(decoded, value);
    assert_eq!(
        json_value_bytes_up_to(&value, 10_000),
        Some(encode_json_plain(&value).len() as u64)
    );
    assert!(decode_worker_json(&CodeJsonValue::Array(Vec::new())).is_none());
    assert!(decode_worker_json(&CodeJsonValue::Null).is_none());
    let negative_zero = CodeJsonValue::Array(vec![CodeJsonValue::Number(-0.0)]);
    assert!(decode_worker_json(&negative_zero).is_none());
    let extra = parse_code_json(r#"[{"kind":"array","length":1,"extra":true},1]"#).unwrap();
    assert!(decode_worker_json(&extra).is_none());
}

#[test]
fn parse_worker_message_rebuilds_hostile_frames() {
    assert!(parse_worker_message(&CodeJsonValue::Null).is_none());
    let call = parse_code_json(
        r#"{"type":"call","id":1,"global":"tools","name":"echo","args":[1],"junk":true}"#,
    )
    .unwrap();
    match parse_worker_message(&call).unwrap() {
        WorkerToHost::Call {
            id,
            global,
            name,
            args,
        } => {
            assert_eq!(id, 1.0);
            assert_eq!(global, "tools");
            assert_eq!(name, "echo");
            assert!(args.is_some());
        }
        other => panic!("expected call, got {other:?}"),
    }
    let missing_args =
        parse_code_json(r#"{"type":"call","id":1,"global":"tools","name":"echo"}"#).unwrap();
    match parse_worker_message(&missing_args).unwrap() {
        WorkerToHost::Call { args: None, .. } => {}
        other => panic!("missing args stay absent, got {other:?}"),
    }
    assert!(
        parse_worker_message(
            &parse_code_json(r#"{"type":"call","id":"1","global":"g","name":"n","args":1}"#)
                .unwrap()
        )
        .is_none()
    );
    let done = parse_code_json(
        r#"{"type":"done","value":[1],"error":{"kind":"exception","message":"boom"},"junk":1}"#,
    )
    .unwrap();
    match parse_worker_message(&done).unwrap() {
        WorkerToHost::Done {
            value: None,
            error: Some(error),
        } => {
            assert_eq!(error.kind.as_str(), "exception");
            assert_eq!(error.message, "boom");
        }
        other => panic!("error drops value, got {other:?}"),
    }
    assert!(matches!(
        parse_worker_message(&parse_code_json(r#"{"type":"output-limit","extra":1}"#).unwrap())
            .unwrap(),
        WorkerToHost::OutputLimit
    ));
    assert!(
        parse_worker_message(&parse_code_json(r#"{"type":"log","text":1}"#).unwrap()).is_none()
    );
    assert!(parse_worker_message(&parse_code_json(r#"{"type":"nope"}"#).unwrap()).is_none());
}

fn namespace(global: &str, error_class: Option<CodeBindingErrorClass>) -> CodeBindingNamespace {
    CodeBindingNamespace {
        global: global.to_owned(),
        functions: vec![(
            "echo".to_owned(),
            binding_fn(|args| async move { Ok(args) }),
        )],
        error_class,
    }
}
