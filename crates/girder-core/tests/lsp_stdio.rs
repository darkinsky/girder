//! Discovery selects installed language servers, and a stdio frame decodes to the server result.

use serde_json::json;

#[test]
fn discovery_keeps_only_programs_that_exist() {
    let present = girder_core::lsp_commands_present(|command| command == "gopls");
    assert_eq!(present, ["gopls"]);
}

#[test]
fn a_stdio_frame_decodes_the_matching_result() {
    let body = json!({"jsonrpc": "2.0", "id": 2, "result": null}).to_string();
    let frame = format!("Content-Length: {}\r\n\r\n{body}", body.len());
    let decoded = girder_core::lsp::stdio::decode_result_frame(frame.as_bytes(), 2);
    assert_eq!(decoded, Some(serde_json::Value::Null));
}
