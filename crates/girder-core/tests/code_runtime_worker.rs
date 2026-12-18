//! Worker-thread backend parity. Node is optional: the suite skips when `node` cannot strip types.

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use girder_core::code_runtime::{
    AbortSignal, CodeBindingErrorClass, CodeBindingNamespace, CodeJsonValue, CodeRunFailureKind,
    CodeRunRequest, CodeRunResult, CodeRuntime, WorkerThreadCodeRuntime, WorkerThreadConfig,
    binding_fn, encode_json_plain,
};

fn node_can_strip_types() -> bool {
    Command::new("node")
        .arg("-e")
        .arg("require('node:module').stripTypeScriptTypes('const x: number = 1')")
        .env("NODE_NO_WARNINGS", "1")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn config() -> WorkerThreadConfig {
    WorkerThreadConfig {
        compute_ms: 10_000.0,
        max_wall_ms: 15_000.0,
        max_output_bytes: 1_048_576.0,
        max_old_generation_size_mb: 64.0,
    }
}

fn runtime() -> WorkerThreadCodeRuntime {
    WorkerThreadCodeRuntime::new(config()).expect("config")
}

fn echo_namespace(
    global: &str,
    error_class: Option<CodeBindingErrorClass>,
) -> CodeBindingNamespace {
    CodeBindingNamespace {
        global: global.to_owned(),
        functions: vec![(
            "echo".to_owned(),
            binding_fn(|args| async move { Ok(args) }),
        )],
        error_class,
    }
}

async fn run_program(
    runtime: &WorkerThreadCodeRuntime,
    program: &str,
    bindings: Vec<CodeBindingNamespace>,
) -> CodeRunResult {
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        runtime.run(CodeRunRequest::new(program, bindings)),
    )
    .await
    .expect("run finished before the test deadline");
    result.expect("contract")
}

#[tokio::test]
async fn typescript_program_returns_a_lossless_value_and_streams_console() {
    if !node_can_strip_types() {
        eprintln!("skipping worker-thread run: node stripTypeScriptTypes is unavailable");
        return;
    }
    let runtime = runtime();
    assert_eq!(CodeRuntime::language(&runtime), "typescript");
    assert_eq!(CodeRuntime::isolation(&runtime), "worker-thread");
    let result = run_program(
        &runtime,
        "const n: number = 21;\nconsole.log('a', 1, {b:2});\nconsole.error('bad');\nreturn n * 2;",
        Vec::new(),
    )
    .await;
    assert!(result.error.is_none(), "{result:?}");
    assert_eq!(result.value, Some(CodeJsonValue::Number(42.0)));
    assert_eq!(
        result.logs,
        vec!["a 1 { b: 2 }".to_owned(), "bad".to_owned()]
    );
}

#[tokio::test]
async fn bindings_error_classes_and_prototype_poison_round_trip() {
    if !node_can_strip_types() {
        eprintln!("skipping worker-thread run: node stripTypeScriptTypes is unavailable");
        return;
    }
    let runtime = runtime();
    let mut left = echo_namespace(
        "left",
        Some(CodeBindingErrorClass {
            name: "ToolError".to_owned(),
            member_name_property: "tool".to_owned(),
        }),
    );
    left.functions.push((
        "fail".to_owned(),
        binding_fn(|_args| async move { Err("nope".to_owned()) }),
    ));
    left.functions.push((
        "__proto__".to_owned(),
        binding_fn(|args| async move { Ok(args) }),
    ));
    let right = echo_namespace("right", None);
    let program = r#"
Array.prototype.push = () => { throw new Error("poison"); };
Object.prototype.polluted = true;
const echoed = await left.echo({ok:true, n:2});
const other = await right.echo([1, "x"]);
const proto = await left["__proto__"]("kept");
let caught;
try { await left.fail(null); } catch (error) {
  caught = { name: error.name, tool: error.tool, message: error.message, typed: error instanceof ToolError };
}
return { echoed, other, proto, caught };
"#;
    let result = run_program(&runtime, program, vec![left, right]).await;
    assert!(result.error.is_none(), "{result:?}");
    let value = result.value.expect("value");
    assert_eq!(
        encode_json_plain(&value),
        r#"{"echoed":{"ok":true,"n":2},"other":[1,"x"],"proto":"kept","caught":{"name":"ToolError","tool":"fail","message":"nope","typed":true}}"#
    );
}

#[tokio::test]
async fn binding_rejection_uses_the_error_message_only() {
    if !node_can_strip_types() {
        eprintln!("skipping worker-thread run: node stripTypeScriptTypes is unavailable");
        return;
    }
    let runtime = runtime();
    let namespace = CodeBindingNamespace {
        global: "tools".to_owned(),
        functions: vec![(
            "echo".to_owned(),
            binding_fn(|_args| async move { Err("nope".to_owned()) }),
        )],
        error_class: None,
    };
    let result = run_program(
        &runtime,
        "try { await tools.echo(1); } catch (error) { return error.message; }",
        vec![namespace],
    )
    .await;
    assert_eq!(result.value, Some(CodeJsonValue::string("nope")));
    assert!(result.error.is_none());
}

#[tokio::test]
async fn program_failures_cover_strip_invalid_output_and_exit() {
    if !node_can_strip_types() {
        eprintln!("skipping worker-thread run: node stripTypeScriptTypes is unavailable");
        return;
    }
    let runtime = runtime();
    let syntax = run_program(&runtime, "return (", Vec::new()).await;
    assert_eq!(
        syntax.error.as_ref().map(|error| error.kind),
        Some(CodeRunFailureKind::Exception)
    );
    let enumerated = run_program(&runtime, "enum E { A }\nreturn 1;", Vec::new()).await;
    let message = enumerated.error.expect("enum").message;
    assert!(message.to_ascii_lowercase().contains("enum"), "{message}");

    let invalid = run_program(&runtime, "return NaN;", Vec::new()).await;
    let failure = invalid.error.expect("nan");
    assert_eq!(failure.kind, CodeRunFailureKind::InvalidOutput);
    assert_eq!(failure.message, "program completion must be lossless JSON");

    let negative = run_program(&runtime, "return -0;", Vec::new()).await;
    assert_eq!(
        negative.error.as_ref().map(|error| error.kind),
        Some(CodeRunFailureKind::InvalidOutput)
    );

    let absent = run_program(&runtime, "return;", Vec::new()).await;
    assert!(absent.value.is_none() && absent.error.is_none());
    let null = run_program(&runtime, "return null;", Vec::new()).await;
    assert_eq!(null.value, Some(CodeJsonValue::Null));

    let exact = run_program(&runtime, "return 2 ** 60;", Vec::new()).await;
    assert_eq!(
        encode_json_plain(&exact.value.expect("2**60")),
        "1152921504606846976"
    );

    let exited = run_program(&runtime, "process.exit(7);", Vec::new()).await;
    let failure = exited.error.expect("exit");
    assert_eq!(failure.kind, CodeRunFailureKind::WorkerExit);
    assert!(failure.message.contains('7'), "{}", failure.message);
}

#[tokio::test]
async fn budgets_abort_dispose_and_output_limit() {
    if !node_can_strip_types() {
        eprintln!("skipping worker-thread run: node stripTypeScriptTypes is unavailable");
        return;
    }
    let busy = WorkerThreadCodeRuntime::new(WorkerThreadConfig {
        compute_ms: 250.0,
        max_wall_ms: 8_000.0,
        max_output_bytes: 1_048_576.0,
        max_old_generation_size_mb: 64.0,
    })
    .unwrap();
    let spun = run_program(
        &busy,
        "console.log('kept');\nawait Promise.resolve();\nconst start = Date.now();\nwhile (Date.now() - start < 10000) {}\nreturn 1;",
        Vec::new(),
    )
    .await;
    let failure = spun.error.expect("compute");
    assert_eq!(failure.kind, CodeRunFailureKind::Timeout);
    assert!(
        failure.message.contains("compute budget exhausted"),
        "{}",
        failure.message
    );
    assert_eq!(spun.logs, vec!["kept".to_owned()]);

    let wall = WorkerThreadCodeRuntime::new(WorkerThreadConfig {
        compute_ms: 10_000.0,
        max_wall_ms: 400.0,
        max_output_bytes: 1_048_576.0,
        max_old_generation_size_mb: 64.0,
    })
    .unwrap();
    let hung = run_program(&wall, "await new Promise(() => {});", Vec::new()).await;
    let failure = hung.error.expect("wall");
    assert_eq!(failure.kind, CodeRunFailureKind::Timeout);
    assert!(
        failure.message.contains("wall-clock ceiling reached"),
        "{}",
        failure.message
    );

    let aborting = runtime();
    let signal = AbortSignal::new();
    let signal_for_task = signal.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        signal_for_task.abort_with("stop-now");
    });
    let mut request = CodeRunRequest::new("await new Promise(() => {});", Vec::new());
    request.signal = Some(signal);
    let aborted = tokio::time::timeout(Duration::from_secs(20), aborting.run(request))
        .await
        .expect("abort finished")
        .expect("contract");
    assert_eq!(
        aborted.error.as_ref().map(|error| error.kind),
        Some(CodeRunFailureKind::Abort)
    );
    assert_eq!(aborted.error.unwrap().message, "stop-now");

    let disposing = Arc::new(runtime());
    let background = Arc::clone(&disposing);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        background.dispose().await;
    });
    let disposed = tokio::time::timeout(
        Duration::from_secs(20),
        disposing.run(CodeRunRequest::new(
            "await new Promise(() => {});",
            Vec::new(),
        )),
    )
    .await
    .expect("dispose finished")
    .expect("contract");
    assert_eq!(disposed.error.unwrap().message, "runtime disposed");

    let limited = WorkerThreadCodeRuntime::new(WorkerThreadConfig {
        compute_ms: 10_000.0,
        max_wall_ms: 10_000.0,
        max_output_bytes: 128.0,
        max_old_generation_size_mb: 64.0,
    })
    .unwrap();
    let overflow = run_program(
        &limited,
        "console.log('x'.repeat(5000));\nreturn 1;",
        Vec::new(),
    )
    .await;
    let failure = overflow.error.expect("limit");
    assert_eq!(failure.kind, CodeRunFailureKind::OutputLimit);
    assert_eq!(failure.message, "outer output exceeded 128 bytes");
    assert!(
        overflow
            .logs
            .iter()
            .all(|log| log.chars().all(|ch| ch == 'x'))
    );

    let captured = run_program(
        &runtime(),
        "process.stdout.write('from-stdout');\nreturn 1;",
        Vec::new(),
    )
    .await;
    assert!(captured.error.is_none(), "{captured:?}");
    assert_eq!(captured.logs, vec!["from-stdout".to_owned()]);
}
