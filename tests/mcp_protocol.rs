//! MCP 协议面：initialize / tools/list / tools/call / 未知方法 / 坏 JSON。
//!
//! 只走 stdio，不依赖网络；检索会因无 embedding 配置自动降级为词法。

use std::io::Write;
use std::process::{Command, Stdio};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_sds-mcp");

fn session(home: &TempDir, lines: &[String]) -> Vec<serde_json::Value> {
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
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("每行都应是合法 JSON"))
        .collect()
}

fn req(id: u64, method: &str, params: serde_json::Value) -> String {
    serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string()
}

#[test]
fn initialize_reports_protocol_and_server_info() {
    let home = TempDir::new().unwrap();
    let resps = session(&home, &[req(1, "initialize", serde_json::json!({}))]);
    assert_eq!(resps.len(), 1);
    let r = &resps[0];
    assert!(r["result"]["protocolVersion"].is_string());
    assert_eq!(r["result"]["serverInfo"]["name"], "sds-mcp");
    assert!(r["result"]["capabilities"]["tools"].is_object());
}

#[test]
fn tools_list_exposes_core_tools() {
    let home = TempDir::new().unwrap();
    let resps = session(&home, &[req(2, "tools/list", serde_json::json!({}))]);
    let tools = resps[0]["result"]["tools"]
        .as_array()
        .expect("tools 应是数组");
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    for want in ["search", "store", "status"] {
        assert!(names.contains(&want), "缺少工具 {want}，实际 {names:?}");
    }
    let search = tools
        .iter()
        .find(|t| t["name"] == "search")
        .expect("应有 search");
    assert_eq!(
        search["inputSchema"]["required"][0], "query",
        "search 必须要求 query"
    );
}

#[test]
fn tools_call_search_on_empty_index_returns_empty_results() {
    let home = TempDir::new().unwrap();
    let resps = session(
        &home,
        &[req(
            3,
            "tools/call",
            serde_json::json!({"name":"search","arguments":{"query":"任意词","mode":"lexical"}}),
        )],
    );
    let text = resps[0]["result"]["content"][0]["text"]
        .as_str()
        .expect("工具结果应是 text");
    let payload: serde_json::Value = serde_json::from_str(text).expect("text 内应是 JSON");
    assert_eq!(payload["_mode"], "lexical");
    assert_eq!(payload["results"].as_array().unwrap().len(), 0);
}

#[test]
fn tools_call_store_then_search_finds_it() {
    let home = TempDir::new().unwrap();
    let resps = session(
        &home,
        &[
            req(
                4,
                "tools/call",
                serde_json::json!({"name":"store","arguments":{"text":"MCP 存入 旧钉坊","source":"mcp-test"}}),
            ),
            req(
                5,
                "tools/call",
                serde_json::json!({"name":"search","arguments":{"query":"旧钉坊","mode":"lexical"}}),
            ),
        ],
    );
    assert_eq!(resps.len(), 2);
    let payload: serde_json::Value =
        serde_json::from_str(resps[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["results"].as_array().unwrap().len(), 1);
}

#[test]
fn unknown_method_and_unknown_tool_return_jsonrpc_errors() {
    let home = TempDir::new().unwrap();
    let resps = session(
        &home,
        &[
            req(6, "no/such/method", serde_json::json!({})),
            req(
                7,
                "tools/call",
                serde_json::json!({"name":"no_such_tool","arguments":{}}),
            ),
        ],
    );
    assert_eq!(resps[0]["error"]["code"], -32601, "未知方法应为 -32601");
    assert!(
        resps[1]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("未知工具"),
        "未知工具应给出可读错误"
    );
}

#[test]
fn malformed_json_returns_parse_error() {
    let home = TempDir::new().unwrap();
    let resps = session(&home, &["{不是 JSON}".to_string()]);
    assert_eq!(resps.len(), 1);
    assert_eq!(resps[0]["error"]["code"], -32700, "坏 JSON 应为 -32700");
}
