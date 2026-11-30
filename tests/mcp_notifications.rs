//! MCP 协议回归：通知（notification，无 id）不得回包。
//!
//! 背景：之前对 `notifications/initialized` 也写了一条 `{"id":null}` 的响应，
//! JSON-RPC 2.0 不允许这样回，MCP 客户端会报
//! `Failed to parse JSONRPC message from server`。

use std::io::Write;
use std::process::{Command, Stdio};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_sds-mcp");

fn run_session(home: &TempDir, lines: &[&str]) -> String {
    let mut child = Command::new(BIN)
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("无法启动 sds-mcp");
    {
        let stdin = child.stdin.as_mut().expect("stdin 不可用");
        for line in lines {
            writeln!(stdin, "{line}").expect("写入 stdin 失败");
        }
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().expect("等待 sds-mcp 退出失败");
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn notification_gets_no_response() {
    let home = TempDir::new().unwrap();
    let stdout = run_session(
        &home,
        &[
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        ],
    );

    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        lines.len(),
        1,
        "只应对带 id 的请求回一条，实际输出：{stdout}"
    );
    let value: serde_json::Value = serde_json::from_str(lines[0]).expect("响应应是合法 JSON");
    assert_eq!(value["id"], 1, "回包的 id 必须对应请求");
    assert!(
        !stdout.contains("\"id\":null"),
        "通知不应产生 id:null 的响应：{stdout}"
    );
}

#[test]
fn notification_only_session_is_silent() {
    let home = TempDir::new().unwrap();
    let stdout = run_session(
        &home,
        &[
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
        ],
    );
    assert!(
        stdout.trim().is_empty(),
        "纯通知会话不应有任何输出，实际：{stdout}"
    );
}
