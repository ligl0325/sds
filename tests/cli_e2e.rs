//! CLI 端到端：真起进程跑 store / status / search / list / export / delete / store-batch / gc。
//!
//! 全部用隔离 `HOME`，不碰真实数据目录；不依赖 embedding 服务（无配置时自动走词法）。

use serde_json::Value;
use std::io::Write;
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_sds")
}

fn run(home: &TempDir, args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .env("HOME", home.path())
        .output()
        .expect("应能执行 sds")
}

fn run_stdin(home: &TempDir, args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(bin())
        .args(args)
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("应能启动 sds");
    child
        .stdin
        .as_mut()
        .expect("stdin 不可用")
        .write_all(stdin.as_bytes())
        .expect("写入 stdin 失败");
    drop(child.stdin.take());
    child.wait_with_output().expect("应能等待 sds 退出")
}

#[test]
fn cli_roundtrip_store_status_search_list_export_delete() {
    let home = TempDir::new().unwrap();

    let out = run(
        &home,
        &[
            "store",
            "端到端甲 北道私埠候石船",
            "--source",
            "e2e",
            "--tags",
            "甲,乙",
        ],
    );
    assert!(
        out.status.success(),
        "store 失败: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = run(&home, &["status", "--json"]);
    assert!(out.status.success());
    let st: Value = serde_json::from_slice(&out.stdout).expect("status 应输出 JSON");
    assert_eq!(st["memories"], 1);
    assert_eq!(st["tmp_files"], 0);
    assert_eq!(st["schema_version"], 1);

    let out = run(&home, &["search", "北道私埠", "--json", "--top", "5"]);
    assert!(
        out.status.success(),
        "search 失败: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let hits: Value = serde_json::from_slice(&out.stdout).expect("search 应输出 JSON 数组");
    let arr = hits.as_array().expect("search 结果是数组");
    assert_eq!(arr.len(), 1, "应命中一条: {hits}");
    assert!(arr[0]["text"].as_str().unwrap().contains("北道私埠"));

    let out = run(&home, &["list", "--json", "--limit", "5"]);
    let listed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);

    let out = run(&home, &["export", "--format", "json"]);
    let exported: Value = serde_json::from_slice(&out.stdout).expect("export 应输出 JSON");
    let rows = exported.as_array().expect("export 是数组");
    assert_eq!(rows.len(), 1);
    let id = rows[0]["id"].as_u64().expect("导出应带 id");

    let out = run(&home, &["delete", &id.to_string()]);
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("已删除"),
        "应提示已删除"
    );

    let out = run(&home, &["status", "--json"]);
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["memories"], 0, "删除后应为空");
}

#[test]
fn cli_delete_missing_id_reports_not_found() {
    let home = TempDir::new().unwrap();
    let out = run(&home, &["delete", "999999"]);
    assert!(out.status.success(), "未找到不应让进程失败");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("未找到"),
        "应提示未找到"
    );
}

#[test]
fn cli_store_batch_from_stdin() {
    let home = TempDir::new().unwrap();
    let stdin = concat!(
        "{\"text\":\"批量甲 北道私埠\",\"source\":\"e2e\",\"tags\":\"批量\"}\n",
        "{\"text\":\"批量乙 旧钉坊\",\"source\":\"e2e\",\"tags\":\"批量\"}\n",
        "\n", // 空行应被跳过
        "{\"text\":\"批量丙 角票断齿\",\"source\":\"e2e\",\"tags\":\"批量\"}\r\n", // CRLF 也要能吃
    );
    let out = run_stdin(
        &home,
        &["store-batch", "--file", "-", "--commit-every", "2"],
        stdin,
    );
    assert!(
        out.status.success(),
        "store-batch 失败: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("新增 3"), "应新增 3 条: {stdout}");

    let out = run(&home, &["status", "--json"]);
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["memories"], 3);

    let out = run(&home, &["search", "角票", "--json"]);
    let hits: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(hits.as_array().unwrap().len(), 1, "CRLF 那行也应入索引");
}

#[test]
fn cli_store_batch_bad_json_reports_line_number() {
    let home = TempDir::new().unwrap();
    let stdin = "{\"text\":\"第一条\"}\n{这不是 JSON}\n";
    let out = run_stdin(&home, &["store-batch", "--file", "-"], stdin);
    assert!(!out.status.success(), "坏 JSON 应让进程失败");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("第 2 行"), "错误信息应带行号: {stderr}");
}

#[test]
fn cli_store_batch_missing_text_reports_line_number() {
    let home = TempDir::new().unwrap();
    let stdin = "{\"text\":\"正常一条\"}\n{\"source\":\"x\"}\n";
    let out = run_stdin(&home, &["store-batch", "--file", "-"], stdin);
    assert!(!out.status.success(), "缺 text 应失败");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("第 2 行"), "错误信息应带行号: {stderr}");
}

#[test]
fn cli_store_batch_commit_every_zero_and_one() {
    for every in ["0", "1"] {
        let home = TempDir::new().unwrap();
        let stdin = "{\"text\":\"甲\"}\n{\"text\":\"乙\"}\n";
        let out = run_stdin(
            &home,
            &["store-batch", "--file", "-", "--commit-every", every],
            stdin,
        );
        assert!(
            out.status.success(),
            "commit-every={every} 失败: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = run(&home, &["status", "--json"]);
        let st: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(st["memories"], 2, "commit-every={every} 应写入 2 条");
    }
}

#[test]
fn cli_gc_on_clean_store_reports_zero() {
    let home = TempDir::new().unwrap();
    run(&home, &["store", "gc 基线"]);
    let out = run(&home, &["gc", "--json"]);
    assert!(
        out.status.success(),
        "gc 失败: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let st: Value = serde_json::from_slice(&out.stdout).expect("gc --json 应输出对象");
    assert_eq!(st["swept_files"], 0);
    assert_eq!(st["remaining_tmp_files"], 0);
    assert_eq!(st["dry_run"], false);
}

#[test]
fn cli_lexical_search_works_without_embedding_config() {
    let home = TempDir::new().unwrap();
    run(&home, &["store", "无向量环境也要能搜 旧钉坊"]);
    let out = run(&home, &["search", "旧钉坊", "--mode", "lexical", "--json"]);
    assert!(
        out.status.success(),
        "lexical 检索失败: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let hits: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(hits.as_array().unwrap().len(), 1);
}
