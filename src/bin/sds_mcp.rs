//! SDS MCP Server — 让任何 AI 助手都能搜索你的本地中文知识库
//!
//! 协议：MCP (Model Context Protocol) over stdio
//! 格式：JSON-RPC 2.0
//!
//! 使用方式：
//!   1. 编译：cargo build --release --bin sds-mcp
//!   2. 配置到 Claude Desktop：
//!
//! ```json
//! {
//!   "mcpServers": {
//!     "sds": {
//!       "command": "/path/to/sds-mcp"
//!     }
//!   }
//! }
//! ```

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

// 复用 SDS 的 index / embedding 模块
use sds::embedding::{EmbedConfig, SearchMode, format_vector_lines, try_query_vector};
use sds::index::{SdsIndex, SdsWriter};

// ── MCP 协议常量 ──

const PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "sds-mcp";
/// 与 Cargo.toml 的 package.version 保持一致，避免两处版本号漂移。
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

// ── JSON-RPC 2.0 消息结构 ──

#[derive(Deserialize)]
struct JsonRpcRequest {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

// ── MCP 工具定义 ──

#[derive(Serialize)]
struct ToolDefinition {
    name: String,
    description: String,
    #[serde(rename = "inputSchema", skip_serializing_if = "Option::is_none")]
    input_schema: Option<Value>,
}

fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "search".into(),
            description: "搜索本地知识库，支持中文分词、标签/来源过滤和向量混合检索".into(),
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "搜索关键词"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["auto", "lexical"],
                        "description": "检索模式：auto=自动（已回填向量且 embedding 可用时走混合检索，否则降级词法）；lexical=强制词法。默认 auto",
                        "default": "auto"
                    },
                    "top": {
                        "type": "number",
                        "description": "返回条数，默认 10",
                        "default": 10
                    },
                    "tag": {
                        "type": "string",
                        "description": "按标签过滤（可选）"
                    },
                    "source": {
                        "type": "string",
                        "description": "按来源过滤（可选）"
                    }
                },
                "required": ["query"]
            })),
        },
        ToolDefinition {
            name: "store".into(),
            description: "存入一条文档到知识库，自动建索引".into(),
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "文档内容"
                    },
                    "source": {
                        "type": "string",
                        "description": "来源，默认 mcp"
                    },
                    "tags": {
                        "type": "string",
                        "description": "逗号分隔的标签"
                    },
                    "type": {
                        "type": "string",
                        "description": "记忆类型，如 fact/rule/preference/summary"
                    },
                    "importance": {
                        "type": "number",
                        "description": "重要性0-100，默认50"
                    },
                    "dedupe": {
                        "type": "boolean",
                        "description": "按文本哈希去重"
                    },
                    "upsert_id": {
                        "type": "number",
                        "description": "按已有ID替换记忆"
                    }
                },
                "required": ["text"]
            })),
        },
        ToolDefinition {
            name: "status".into(),
            description: "查询索引状态：文档总数、索引大小、路径".into(),
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {}
            })),
        },
        ToolDefinition {
            name: "list_tags".into(),
            description: "列出所有标签".into(),
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {}
            })),
        },
    ]
}

// ── 工具执行 ──

fn execute_tool(data_dir: &Path, name: &str, args: &Value) -> Result<Value> {
    match name {
        "search" => {
            let query = args["query"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("search: 缺少 query 参数"))?;
            let top = args["top"].as_u64().unwrap_or(10) as usize;
            let tag = args["tag"].as_str();
            let source = args["source"].as_str();
            let mode_raw = args["mode"].as_str().unwrap_or("auto");
            let mode = SearchMode::parse(mode_raw).ok_or_else(|| {
                anyhow::anyhow!(
                    "search: 无效的 mode '{mode_raw}'（可选 auto / lexical，默认 auto）"
                )
            })?;

            let index = SdsIndex::open_readonly(data_dir)?;
            // 与 CLI sds search 共用同一套 auto/lexical 降级逻辑
            let plan = try_query_vector(&index, query, mode);
            let results = match plan.vector.as_deref() {
                Some(query_vector) => {
                    index.search_with_vector(query, top, tag, source, Some(query_vector))?
                }
                None => index.search(query, top, tag, source)?,
            };
            let text = serde_json::to_string_pretty(&serde_json::json!({
                // 实际使用的检索路由：hybrid=向量混合检索；lexical=纯词法
                "_mode": plan.route(),
                "results": results,
            }))?;
            Ok(serde_json::json!({
                "content": [
                    {
                        "type": "text",
                        "text": text
                    }
                ]
            }))
        }
        "store" => {
            let text = args["text"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("store: 缺少 text 参数"))?;
            let source = args["source"].as_str().unwrap_or("mcp");
            let tags = args["tags"].as_str().unwrap_or("");
            let memory_type = args["type"].as_str().unwrap_or("fact");
            let importance = args["importance"].as_f64().unwrap_or(50.0);
            let dedupe = args["dedupe"].as_bool().unwrap_or(false);
            let upsert_id = args["upsert_id"].as_u64();

            let mut writer = SdsWriter::open(data_dir)?;
            let mem = if let Some(id) = upsert_id {
                writer.replace(id, text, source, tags, memory_type, importance)?
            } else {
                writer.store_with_options(text, source, tags, memory_type, importance, dedupe)?
            };
            Ok(serde_json::json!({
                "content": [
                    {
                        "type": "text",
                        "text": format!("已存入文档 #{}\n来源: {}\n标签: {}", mem.id, mem.source, mem.tags)
                    }
                ]
            }))
        }
        "status" => {
            let index = SdsIndex::open_readonly(data_dir)?;
            let status = index.status();
            // 与 CLI sds status 一致：按需追加向量旁车 / embedding 配置信息
            let vector_lines = format_vector_lines(
                index.vector_stats(),
                EmbedConfig::load()
                    .as_ref()
                    .map(|cfg| (cfg.url.as_str(), cfg.model.as_str())),
            );
            let mut text = format!(
                "文档总数: {}\n索引大小: {}\n索引路径: {}",
                status.memories, status.index_size, status.index_path
            );
            for line in vector_lines.lines() {
                text.push('\n');
                text.push_str(line);
            }
            Ok(serde_json::json!({
                "content": [
                    {
                        "type": "text",
                        "text": text
                    }
                ]
            }))
        }
        "list_tags" => {
            // 从所有文档中收集唯一标签
            let index = SdsIndex::open_readonly(data_dir)?;
            let all = index.all()?;
            let mut tags_set: std::collections::BTreeSet<String> =
                std::collections::BTreeSet::new();
            for mem in &all {
                for tag in mem.tags.split(',') {
                    let t = tag.trim();
                    if !t.is_empty() {
                        tags_set.insert(t.to_string());
                    }
                }
            }
            let mut tags: Vec<String> = tags_set.into_iter().collect();
            tags.sort();

            let mut result = String::new();
            for (i, tag) in tags.iter().enumerate() {
                result.push_str(&format!("{}. {}\n", i + 1, tag));
            }
            if result.is_empty() {
                result = "暂无标签".to_string();
            }

            Ok(serde_json::json!({
                "content": [
                    {
                        "type": "text",
                        "text": result
                    }
                ]
            }))
        }
        _ => Err(anyhow::anyhow!("未知工具: {}", name)),
    }
}

// ── 数据目录 ──

fn data_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".sds")
}

// ── 主循环 ──

fn main() -> Result<()> {
    // 打开索引
    let sds_dir = data_dir();
    std::fs::create_dir_all(&sds_dir)?;

    // 设置权限锁（仅当前用户可读）
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&sds_dir) {
            let mut perms = meta.permissions();
            perms.set_mode(0o700);
            let _ = std::fs::set_permissions(&sds_dir, perms);
        }
    }

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut stdout = stdout.lock();

    // 主循环：逐行读取 JSON-RPC 请求
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };

        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }

        let request: JsonRpcRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let resp = JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: None,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("Parse error: {}", e),
                        data: None,
                    }),
                };
                let _ = writeln!(stdout, "{}", serde_json::to_string(&resp)?);
                let _ = stdout.flush();
                continue;
            }
        };

        // A request without an "id" is a notification (JSON-RPC 2.0) and must never be
        // answered. Replying with "id": null is not a valid JSON-RPC message: the MCP
        // client cannot parse it and logs "Failed to parse JSONRPC message from server".
        if request.id.is_none() {
            continue;
        }

        let response = handle_request(&sds_dir, &request);
        let resp_str = serde_json::to_string(&response)?;
        let _ = writeln!(stdout, "{}", resp_str);
        let _ = stdout.flush();
    }

    Ok(())
}

fn handle_request(data_dir: &Path, request: &JsonRpcRequest) -> JsonRpcResponse {
    let id = request.id.clone();

    match request.method.as_str() {
        // ── MCP 初始化 ──
        "initialize" => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(serde_json::json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": SERVER_VERSION
                }
            })),
            error: None,
        },

        // ── 初始化通知（无需响应） ──
        // 通知已在分发前被过滤（见 main 循环），这个分支不会被写出。
        "notifications/initialized" => {
            JsonRpcResponse {
                jsonrpc: "2.0",
                id: None, // 通知无 id
                result: None,
                error: None,
            }
        }

        // ── 列出工具 ──
        "tools/list" => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(serde_json::json!({
                "tools": tool_definitions()
            })),
            error: None,
        },

        // ── 调用工具 ──
        "tools/call" => {
            let empty_obj = serde_json::json!({});
            let params = request.params.as_ref().unwrap_or(&empty_obj);
            let tool_name = params["name"].as_str().unwrap_or("");
            let arguments = params.get("arguments").unwrap_or(&empty_obj);

            match execute_tool(data_dir, tool_name, arguments) {
                Ok(result) => JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(result),
                    error: None,
                },
                Err(e) => JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32603,
                        message: format!("Tool execution error: {}", e),
                        data: None,
                    }),
                },
            }
        }

        // ── 未知方法 ──
        _ => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code: -32601,
                message: format!("Method not found: {}", request.method),
                data: None,
            }),
        },
    }
}
