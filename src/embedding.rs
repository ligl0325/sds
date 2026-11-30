//! Embedding 配置与 OpenAI 兼容 HTTP embedder。
//!
//! 配置来源（优先级从高到低）：
//! 1. 环境变量 `SDS_EMBED_URL` / `SDS_EMBED_MODEL` / `SDS_EMBED_DIM`
//! 2. `~/.sds/embed.json`，格式 `{"url":..., "model":..., "dim":512}`
//!
//! 另有可选的 `max_tokens`（env `SDS_EMBED_MAX_TOKENS` 或 json 同名字段），
//! 缺省 480：embed 前对超长输入做近似截断，避免超出小上下文模型上限。
//!
//! 两者皆缺、或 dim 解析失败/为 0 时返回 `None`（视为未配置语义检索）。

use anyhow::{Context, bail};
use serde::Deserialize;

use crate::index::SdsIndex;

const ENV_URL: &str = "SDS_EMBED_URL";
const ENV_MODEL: &str = "SDS_EMBED_MODEL";
const ENV_DIM: &str = "SDS_EMBED_DIM";
const ENV_MAX_TOKENS: &str = "SDS_EMBED_MAX_TOKENS";

/// 默认截断上限：给特殊 token 留余量（bge 训练上下文 512）。
const DEFAULT_MAX_TOKENS: usize = 480;

/// 按 bge 分词近似估算单个字符的 token 数。
/// CJK 全角字符按 1 token，其余按 0.25（≈4 字符/token）。
fn char_token_weight(c: char) -> f64 {
    const CJK_RANGES: [(std::ops::RangeInclusive<char>, f64); 5] = [
        ('\u{3000}'..='\u{303F}', 1.0), // CJK 符号与标点
        ('\u{3400}'..='\u{4DBF}', 1.0), // CJK 扩展 A
        ('\u{4E00}'..='\u{9FFF}', 1.0), // CJK 统一表意文字
        ('\u{F900}'..='\u{FAFF}', 1.0), // CJK 兼容表意文字
        ('\u{FF00}'..='\u{FFEF}', 1.0), // 全角形式
    ];
    for (range, weight) in CJK_RANGES {
        if range.contains(&c) {
            return weight;
        }
    }
    0.25
}

/// 按 bge 分词近似估算并截断到 `max_tokens`。
///
/// 无 tokenizer 时用保守字符数近似：中文 1 字≈1 token，
/// ASCII 平均 4 字符≈1 token。返回截断后的文本；若未超限原样返回。
pub fn truncate_for_embedding(text: &str, max_tokens: usize) -> String {
    let mut used = 0.0f64;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        used += char_token_weight(c);
        if used > max_tokens as f64 {
            out.push('…');
            return out;
        }
        out.push(c);
    }
    out
}

/// Embedding 服务配置。
#[derive(Debug, Clone)]
pub struct EmbedConfig {
    pub url: String,
    pub model: String,
    pub dim: usize,
    /// 发送前对单条输入的近似 token 截断上限（安全阀，非强校验）。
    pub max_tokens: usize,
}

#[derive(Debug, Deserialize)]
struct EmbedConfigFile {
    url: String,
    model: String,
    dim: usize,
    /// 旧版 embed.json 可能没有该字段，缺省走 DEFAULT_MAX_TOKENS。
    #[serde(default)]
    max_tokens: usize,
}

impl EmbedConfig {
    /// 加载配置：环境变量优先，其次 `~/.sds/embed.json`；无有效配置返回 None。
    ///
    /// 只要设置了任一 `SDS_EMBED_*` 环境变量就不再回落到文件配置：
    /// 组合不完整或无效时打印一行警告并返回 `None`，
    /// 仅在完全没有 `SDS_EMBED_*` 变量时才读取 `embed.json`。
    pub fn load() -> Option<Self> {
        // 1) 环境变量（max_tokens 是可选安全阀，不参与完整性判断）
        let env_url = std::env::var(ENV_URL).ok();
        let env_model = std::env::var(ENV_MODEL).ok();
        let env_dim = std::env::var(ENV_DIM).ok();
        if env_url.is_some() || env_model.is_some() || env_dim.is_some() {
            let cfg = match (env_url, env_model, env_dim) {
                (Some(url), Some(model), Some(raw)) => raw
                    .parse::<usize>()
                    .ok()
                    .and_then(|dim| Self::validate(url, model, dim)),
                _ => None,
            };
            if cfg.is_none() {
                eprintln!("[sds] 环境变量 embedding 配置不完整，已忽略");
                return None;
            }
            return Some(Self::with_env_max_tokens(cfg.expect("上方已检查为 Some")));
        }

        // 2) ~/.sds/embed.json
        let home = dirs::home_dir()?;
        let path = home.join(".sds").join("embed.json");
        let raw = std::fs::read_to_string(path).ok()?;
        let file: EmbedConfigFile = serde_json::from_str(&raw).ok()?;
        Self::validate(file.url, file.model, file.dim)
            .map(Self::with_env_max_tokens)
            .map(|cfg| Self::with_file_max_tokens(cfg, file.max_tokens))
    }

    /// 叠加环境变量 `SDS_EMBED_MAX_TOKENS`：解析失败或为 0 时回落默认值。
    fn with_env_max_tokens(mut cfg: Self) -> Self {
        cfg.max_tokens = std::env::var(ENV_MAX_TOKENS)
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_MAX_TOKENS);
        cfg
    }

    /// 叠加 embed.json 的 `max_tokens`：缺失或为 0 时回落默认值。
    fn with_file_max_tokens(mut cfg: Self, max_tokens: usize) -> Self {
        if cfg.max_tokens == DEFAULT_MAX_TOKENS && max_tokens > 0 {
            cfg.max_tokens = max_tokens;
        }
        cfg
    }

    /// 校验并构造配置；dim 为 0 视为无效。max_tokens 非法时回落默认值。
    fn validate(url: String, model: String, dim: usize) -> Option<Self> {
        if dim == 0 || url.is_empty() || model.is_empty() {
            return None;
        }
        Some(Self {
            url,
            model,
            dim,
            max_tokens: DEFAULT_MAX_TOKENS,
        })
    }
}

/// 可插拔的向量化接口。
pub trait Embedder {
    fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>>;
}

/// 通过 OpenAI 兼容 `/embeddings` 接口获取向量的 HTTP 实现。
pub struct HttpEmbedder {
    cfg: EmbedConfig,
    client: reqwest::blocking::Client,
}

#[derive(Debug, serde::Serialize)]
struct EmbedRequest<'a> {
    model: &'a str,
    input: &'a [String],
}

#[derive(Debug, Deserialize)]
struct EmbedResponse {
    data: Vec<EmbedData>,
}

#[derive(Debug, Deserialize)]
struct EmbedData {
    /// OpenAI 兼容接口应返回该项在输入中的下标；缺失时退化为按序。
    index: Option<usize>,
    embedding: Vec<f32>,
}

impl HttpEmbedder {
    pub fn new(cfg: EmbedConfig) -> anyhow::Result<Self> {
        let mut builder = reqwest::blocking::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(3))
            .timeout(std::time::Duration::from_secs(30));
        // 本地 embedding 服务（llama-server 等）必须绕过系统代理：
        // reqwest 默认读 http_proxy/all_proxy，会把 127.0.0.1 也发给代理，
        // 常见 Clash 拦截 localhost 后回 502。检测回环/本机地址时强制直连。
        if is_loopback_url(&cfg.url) {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .context("构建 reqwest HTTP client 失败（请检查 TLS 后端或代理设置，如 HTTPS_PROXY/SSL_CERT_FILE）")?;
        Ok(Self { cfg, client })
    }
}

/// 判断 URL 是否指向本机回环地址。覆盖本机 embedding 服务的常见写法。
fn is_loopback_url(url: &str) -> bool {
    let s = url.trim_start();
    s.starts_with("http://127.0.0.1")
        || s.starts_with("http://localhost")
        || s.starts_with("http://[::1]")
        || s.starts_with("https://127.0.0.1")
        || s.starts_with("https://localhost")
        || s.starts_with("https://[::1]")
}

impl Embedder for HttpEmbedder {
    fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        // 发送前按 max_tokens 截断超长输入（小上下文模型的安全阀）
        let input: Vec<String> = texts
            .iter()
            .map(|t| truncate_for_embedding(t, self.cfg.max_tokens))
            .collect();
        let body = EmbedRequest {
            model: &self.cfg.model,
            input: &input,
        };
        let resp: EmbedResponse = self
            .client
            .post(&self.cfg.url)
            .json(&body)
            .send()
            .with_context(|| format!("embedding 请求失败: {}", self.cfg.url))?
            .error_for_status()
            .with_context(|| format!("embedding 服务返回错误状态: {}", self.cfg.url))?
            .json()
            .with_context(|| format!("解析 embedding 响应失败: {}", self.cfg.url))?;

        if resp.data.len() != texts.len() {
            bail!(
                "embedding 响应数量不匹配: 请求 {} 条, 返回 {} 条 ({})",
                texts.len(),
                resp.data.len(),
                self.cfg.url
            );
        }
        for d in &resp.data {
            if d.embedding.len() != self.cfg.dim {
                bail!(
                    "embedding 维度不匹配: 期望 {}, 实际 {} (model={}, url={})",
                    self.cfg.dim,
                    d.embedding.len(),
                    self.cfg.model,
                    self.cfg.url
                );
            }
            if d.embedding.iter().any(|v| !v.is_finite()) {
                bail!(
                    "embedding 含非有限值（NaN/inf）: model={}, url={}",
                    self.cfg.model,
                    self.cfg.url
                );
            }
        }

        // 按 data[i].index 重排；任一 index 缺失或越界则退化为按序
        if resp
            .data
            .iter()
            .all(|d| matches!(d.index, Some(i) if i < resp.data.len()))
        {
            let mut ordered: Vec<Vec<f32>> = Vec::with_capacity(resp.data.len());
            ordered.resize(resp.data.len(), Vec::new());
            for d in resp.data {
                let slot = &mut ordered[d.index.expect("上方已检查为 Some")];
                *slot = d.embedding;
            }
            Ok(ordered)
        } else {
            Ok(resp.data.into_iter().map(|d| d.embedding).collect())
        }
    }
}

// ── 共享检索路由：CLI 与 MCP server 复用同一套 auto/lexical 降级逻辑 ──

/// embedding 降级统一提示前缀。
pub const EMBED_FALLBACK_MSG: &str = "[sds] embedding 不可用，已降级词法检索";

/// 检索模式：`auto` 尝试混合检索，失败静默降级词法；`lexical` 强制词法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Auto,
    Lexical,
}

impl SearchMode {
    /// 解析模式字符串；未知值返回 None。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "auto" => Some(Self::Auto),
            "lexical" => Some(Self::Lexical),
            _ => None,
        }
    }
}

/// 查询向量构建结果。
///
/// - `vector = Some` → 走混合（hybrid）检索；
/// - `vector = None` → 走纯词法；`notice` 仅在"已回填向量但 embedding 不可用"
///   这类值得告知用户的场景给出，纯词法安装保持静默。
#[derive(Debug, Default)]
pub struct QueryVectorPlan {
    pub vector: Option<Vec<f32>>,
    pub notice: Option<String>,
}

impl QueryVectorPlan {
    /// 实际使用的检索路由名："hybrid" 或 "lexical"。
    pub fn route(&self) -> &'static str {
        if self.vector.is_some() {
            "hybrid"
        } else {
            "lexical"
        }
    }
}

/// 为单条查询文本生成向量；任何失败都视为 embedding 不可用。
pub fn build_query_vector(cfg: EmbedConfig, query: &str) -> anyhow::Result<Vec<f32>> {
    let query = crate::index::clamp_query(query);
    use crate::embedding::Embedder;

    let embedder = HttpEmbedder::new(cfg)?;
    let vectors = embedder.embed(&[query.to_string()])?;
    vectors
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("embedding 服务返回空结果"))
}

/// auto 模式下为查询构建向量；任何一步不可用都降级为 None。
///
/// 与 CLI/MCP 无关的共享逻辑：
/// 1. lexical 模式或索引没有向量旁车 → 静默跳过（避免白打一次 HTTP）；
/// 2. 有向量却没配 embedding → notice 提示；
/// 3. embedding 请求失败 / 维度不匹配 → notice 带 EMBED_FALLBACK_MSG 前缀；
/// 4. 成功 → vector = Some。
pub fn try_query_vector(index: &SdsIndex, query: &str, mode: SearchMode) -> QueryVectorPlan {
    if mode == SearchMode::Lexical || !index.has_vectors() {
        return QueryVectorPlan::default();
    }

    let Some(config) = EmbedConfig::load() else {
        return QueryVectorPlan {
            vector: None,
            notice: Some("已回填向量但未配置 embedding，本次为词法检索".to_string()),
        };
    };

    match build_query_vector(config, query) {
        Ok(vector) => match index.vector_dim() {
            // 查询向量维度必须与向量旁车一致，否则 search_with_vector 会报错；
            // 维度不匹配同样视为 embedding 不可用，走纯词法而非退出。
            Some(dim) if dim != vector.len() => QueryVectorPlan {
                vector: None,
                notice: Some(format!(
                    "{EMBED_FALLBACK_MSG}: 查询向量维度 {} 与向量库维度 {} 不符",
                    vector.len(),
                    dim
                )),
            },
            _ => QueryVectorPlan {
                vector: Some(vector),
                notice: None,
            },
        },
        Err(err) => QueryVectorPlan {
            vector: None,
            notice: Some(format!("{EMBED_FALLBACK_MSG}: {err}")),
        },
    }
}

/// status 输出中"向量 / Embedding"两行的格式化。
///
/// - 有向量：`向量: {count} 条 × {dim}维 (vectors.bin)`
/// - 有配置：`Embedding: {url} ({model})`
/// - 有向量但没配置：`Embedding: 未配置（检索为词法模式）`
/// - 两者皆无：空串（一行都不显示）
pub fn format_vector_lines(
    vector_stats: Option<(usize, usize)>,
    embed: Option<(&str, &str)>,
) -> String {
    let mut lines: Vec<String> = Vec::with_capacity(2);
    if let Some((count, dim)) = vector_stats {
        lines.push(format!("向量: {count} 条 × {dim}维 (vectors.bin)"));
        if embed.is_none() {
            lines.push("Embedding: 未配置（检索为词法模式）".to_string());
        }
    }
    if let Some((url, model)) = embed {
        lines.push(format!("Embedding: {url} ({model})"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    // 这些测试会修改进程级环境变量（SDS_EMBED_* 与 HOME），
    // 用全局互斥锁串行化，避免并行测试互相污染。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const T_URL: &str = "SDS_EMBED_URL";
    const T_MODEL: &str = "SDS_EMBED_MODEL";
    const T_DIM: &str = "SDS_EMBED_DIM";
    const T_MAX_TOKENS: &str = "SDS_EMBED_MAX_TOKENS";

    /// 持有期间独占环境变量；Drop 时清理 SDS_EMBED_* 并恢复 HOME。
    struct EnvGuard {
        orig_home: Option<String>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn acquire() -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let orig_home = std::env::var("HOME").ok();
            for k in [T_URL, T_MODEL, T_DIM, T_MAX_TOKENS] {
                unsafe { std::env::remove_var(k) };
            }
            Self {
                orig_home,
                _lock: lock,
            }
        }

        unsafe fn set(key: &str, val: &str) {
            // SAFETY: 测试持有 ENV_LOCK 串行化，且 EnvGuard Drop 时清理，
            // 无其他线程并发读写这些变量。
            unsafe { std::env::set_var(key, val) };
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for k in [T_URL, T_MODEL, T_DIM, T_MAX_TOKENS] {
                unsafe { std::env::remove_var(k) };
            }
            if let Some(home) = &self.orig_home {
                unsafe { std::env::set_var("HOME", home) };
            }
        }
    }

    #[test]
    fn env_vars_take_priority_over_file() {
        let _g = EnvGuard::acquire();
        unsafe {
            EnvGuard::set(T_URL, "http://env.example.com/v1/embeddings");
            EnvGuard::set(T_MODEL, "bge-m3");
            EnvGuard::set(T_DIM, "1024");
        }
        let cfg = EmbedConfig::load().expect("环境变量齐全时应加载成功");
        assert_eq!(cfg.url, "http://env.example.com/v1/embeddings");
        assert_eq!(cfg.model, "bge-m3");
        assert_eq!(cfg.dim, 1024);
    }

    #[test]
    fn invalid_dim_is_none() {
        let _g = EnvGuard::acquire();
        // dim 非数字
        unsafe {
            EnvGuard::set(T_URL, "http://x.invalid");
            EnvGuard::set(T_MODEL, "m");
            EnvGuard::set(T_DIM, "not-a-number");
        }
        assert!(EmbedConfig::load().is_none(), "dim 非法应返回 None");
        // dim 为 0
        unsafe { EnvGuard::set(T_DIM, "0") };
        assert!(EmbedConfig::load().is_none(), "dim=0 应返回 None");
    }

    #[test]
    fn no_config_returns_none() {
        let _g = EnvGuard::acquire();
        // 指向一个不存在 embed.json 的 HOME，且无环境变量
        let tmp = tempfile::tempdir().expect("创建临时目录");
        unsafe { std::env::set_var("HOME", tmp.path()) };
        assert!(
            EmbedConfig::load().is_none(),
            "无环境变量且无 embed.json 应返回 None"
        );
    }

    #[test]
    fn http_embedder_dimension_mismatch_bails() {
        // 本地起一个假 embeddings 服务，返回错误维度
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line) {
                if n == 0 || line.trim().is_empty() {
                    break;
                }
                line.clear();
            }
            let body = r#"{"data":[{"index":0,"embedding":[0.5]}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
        });

        let cfg = EmbedConfig {
            url: format!("http://127.0.0.1:{port}/v1/embeddings"),
            model: "test-model".into(),
            dim: 4,
            max_tokens: 480,
        };
        let emb = HttpEmbedder::new(cfg).expect("构建 embedder 不应失败");
        let err = emb
            .embed(&["你好".to_string()])
            .expect_err("维度不符应报错");
        assert!(err.to_string().contains("维度"), "错误应提及维度: {err}");
        server.join().unwrap();
    }

    /// 起一个假 embeddings 服务，body 为指定 JSON。
    fn spawn_fake_server(body: String) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line) {
                if n == 0 || line.trim().is_empty() {
                    break;
                }
                line.clear();
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
        });
        (addr, server)
    }

    fn test_embedder(addr: std::net::SocketAddr, dim: usize) -> HttpEmbedder {
        HttpEmbedder::new(EmbedConfig {
            url: format!("http://{addr}/v1/embeddings"),
            model: "test-model".into(),
            dim,
            max_tokens: 480,
        })
        .expect("构建 embedder 不应失败")
    }

    #[test]
    fn partial_env_config_returns_none_and_does_not_fall_back() {
        let _g = EnvGuard::acquire();
        // HOME 指向一个带有效 embed.json 的目录，用于验证不回落
        let tmp = tempfile::tempdir().expect("创建临时目录");
        std::fs::write(
            tmp.path().join("embed.json"),
            r#"{"url":"http://file.example/v1","model":"file-model","dim":8}"#,
        )
        .unwrap();
        unsafe { std::env::set_var("HOME", tmp.path()) };

        // 只配 URL（缺 MODEL 和 DIM）→ None，且不回落到文件配置
        unsafe { EnvGuard::set(T_URL, "http://env.example.com/v1/embeddings") };
        assert!(
            EmbedConfig::load().is_none(),
            "部分环境配置应返回 None 且不回落到 embed.json"
        );

        // 三项齐全但 dim 非法 → 同样 None 且不回落
        unsafe {
            EnvGuard::set(T_MODEL, "bge-m3");
            EnvGuard::set(T_DIM, "abc");
        }
        assert!(EmbedConfig::load().is_none(), "dim 非法应返回 None");
    }

    #[test]
    fn embeddings_are_reordered_by_index() {
        let (addr, server) = spawn_fake_server(
            // 服务端乱序返回：index=1 的在前
            r#"{"data":[{"index":1,"embedding":[0.0,1.0,0.0,0.0]},{"index":0,"embedding":[1.0,0.0,0.0,0.0]}]}"#.to_string(),
        );
        let emb = test_embedder(addr, 4);
        let out = emb
            .embed(&["a".to_string(), "b".to_string()])
            .expect("应成功");
        assert_eq!(out[0], vec![1.0, 0.0, 0.0, 0.0], "index=0 的向量应排第一");
        assert_eq!(out[1], vec![0.0, 1.0, 0.0, 0.0]);
        server.join().unwrap();
    }

    #[test]
    fn missing_index_falls_back_to_response_order() {
        let (addr, server) = spawn_fake_server(
            r#"{"data":[{"embedding":[1.0,0.0,0.0,0.0]},{"embedding":[0.0,1.0,0.0,0.0]}]}"#
                .to_string(),
        );
        let emb = test_embedder(addr, 4);
        let out = emb
            .embed(&["a".to_string(), "b".to_string()])
            .expect("应成功");
        assert_eq!(out[0], vec![1.0, 0.0, 0.0, 0.0]);
        assert_eq!(out[1], vec![0.0, 1.0, 0.0, 0.0]);
        server.join().unwrap();
    }

    #[test]
    fn non_finite_embedding_bails() {
        let (addr, server) = spawn_fake_server(
            // serde_json 不支持 NaN/inf 字面量，用极大数溢出为 inf
            r#"{"data":[{"index":0,"embedding":[1e70,0.0,0.0,0.0]}]}"#.to_string(),
        );
        let emb = test_embedder(addr, 4);
        let err = emb.embed(&["a".to_string()]).expect_err("NaN/inf 应报错");
        assert!(
            err.to_string().contains("非有限"),
            "错误应提及非有限值: {err}"
        );
        server.join().unwrap();
    }

    // ── try_query_vector / format_vector_lines ──

    use crate::index::{SdsIndex, SdsWriter};
    use crate::vector_store::VectorStore;

    /// 建一个带 1 条文档 + dim 维向量旁车的临时数据目录。
    fn setup_dir_with_vectors(dim: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("创建临时目录");
        let mut writer = SdsWriter::open(dir.path()).expect("初始化索引不应失败");
        let mem = writer
            .store_with_options("测试文档内容", "test", "", "fact", 50.0, false)
            .expect("存入测试文档不应失败");
        let mut vs = VectorStore::new(dim);
        vs.upsert(mem.id, &vec![0.5f32; dim])
            .expect("写入向量不应失败");
        vs.save(dir.path()).expect("保存向量不应失败");
        dir
    }

    #[test]
    fn search_mode_parse() {
        assert_eq!(SearchMode::parse("auto"), Some(SearchMode::Auto));
        assert_eq!(SearchMode::parse("lexical"), Some(SearchMode::Lexical));
        assert_eq!(SearchMode::parse("hybrid"), None);
        assert_eq!(SearchMode::parse(""), None);
    }

    #[test]
    fn format_vector_lines_four_combinations() {
        // 有向量 + 有配置：两行
        assert_eq!(
            format_vector_lines(
                Some((6912, 512)),
                Some(("http://localhost:11434/v1/embeddings", "bge-m3"))
            ),
            "向量: 6912 条 × 512维 (vectors.bin)\n\
             Embedding: http://localhost:11434/v1/embeddings (bge-m3)"
        );
        // 有向量 + 无配置：向量行 + 提示词法模式
        assert_eq!(
            format_vector_lines(Some((6912, 512)), None),
            "向量: 6912 条 × 512维 (vectors.bin)\nEmbedding: 未配置（检索为词法模式）"
        );
        // 无向量 + 有配置：只显示 Embedding 行
        assert_eq!(
            format_vector_lines(None, Some(("http://x/v1", "m"))),
            "Embedding: http://x/v1 (m)"
        );
        // 都无：不显示
        assert_eq!(format_vector_lines(None, None), "");
    }

    #[test]
    fn no_vectors_degrades_silently_even_when_configured() {
        let _g = EnvGuard::acquire();
        unsafe {
            EnvGuard::set(T_URL, "http://env.example.com/v1/embeddings");
            EnvGuard::set(T_MODEL, "bge-m3");
            EnvGuard::set(T_DIM, "512");
        }
        let dir = tempfile::tempdir().expect("创建临时目录");
        let _writer = SdsWriter::open(dir.path()).expect("初始化索引不应失败");
        let index = SdsIndex::open_readonly(dir.path()).expect("打开索引不应失败");

        let plan = try_query_vector(&index, "查询", SearchMode::Auto);
        assert!(plan.vector.is_none());
        assert!(plan.notice.is_none(), "无向量的纯词法安装应保持静默");
        assert_eq!(plan.route(), "lexical");
    }

    #[test]
    fn vectors_without_config_notices_lexical_fallback() {
        let _g = EnvGuard::acquire();
        let home = tempfile::tempdir().expect("创建临时目录");
        unsafe { std::env::set_var("HOME", home.path()) };
        let dir = setup_dir_with_vectors(4);
        let index = SdsIndex::open_readonly(dir.path()).expect("打开索引不应失败");

        let plan = try_query_vector(&index, "查询", SearchMode::Auto);
        assert!(plan.vector.is_none());
        let notice = plan.notice.as_deref().expect("有向量但无配置应有降级提示");
        assert!(notice.contains("未配置"), "提示应提及未配置: {notice}");
        assert_eq!(plan.route(), "lexical");
    }

    #[test]
    fn http_failure_degrades_with_fallback_notice() {
        let _g = EnvGuard::acquire();
        // 指向必然拒绝连接的端口
        unsafe {
            EnvGuard::set(T_URL, "http://127.0.0.1:9/v1/embeddings");
            EnvGuard::set(T_MODEL, "bge-m3");
            EnvGuard::set(T_DIM, "4");
        }
        let dir = setup_dir_with_vectors(4);
        let index = SdsIndex::open_readonly(dir.path()).expect("打开索引不应失败");

        let plan = try_query_vector(&index, "查询", SearchMode::Auto);
        assert!(plan.vector.is_none());
        let notice = plan.notice.as_deref().expect("HTTP 失败应有降级提示");
        assert!(
            notice.contains(EMBED_FALLBACK_MSG),
            "提示应带统一降级前缀: {notice}"
        );
        assert_eq!(plan.route(), "lexical");
    }

    #[test]
    fn dim_mismatch_degrades_with_notice() {
        let _g = EnvGuard::acquire();
        // 服务返回 8 维，而向量旁车是 4 维
        let (addr, server) = spawn_fake_server(
            r#"{"data":[{"index":0,"embedding":[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8]}]}"#.to_string(),
        );
        unsafe {
            EnvGuard::set(T_URL, &format!("http://{addr}/v1/embeddings"));
            EnvGuard::set(T_MODEL, "test-model");
            EnvGuard::set(T_DIM, "8");
        }
        let dir = setup_dir_with_vectors(4);
        let index = SdsIndex::open_readonly(dir.path()).expect("打开索引不应失败");

        let plan = try_query_vector(&index, "查询", SearchMode::Auto);
        assert!(plan.vector.is_none());
        let notice = plan.notice.as_deref().expect("维度不匹配应有降级提示");
        assert!(notice.contains("不符"), "提示应提及维度不匹配: {notice}");
        server.join().unwrap();
    }

    #[test]
    fn healthy_config_yields_hybrid_route() {
        let _g = EnvGuard::acquire();
        let (addr, server) = spawn_fake_server(
            r#"{"data":[{"index":0,"embedding":[1.0,0.0,0.0,0.0]}]}"#.to_string(),
        );
        unsafe {
            EnvGuard::set(T_URL, &format!("http://{addr}/v1/embeddings"));
            EnvGuard::set(T_MODEL, "test-model");
            EnvGuard::set(T_DIM, "4");
        }
        let dir = setup_dir_with_vectors(4);
        let index = SdsIndex::open_readonly(dir.path()).expect("打开索引不应失败");

        let plan = try_query_vector(&index, "查询", SearchMode::Auto);
        assert_eq!(plan.vector, Some(vec![1.0, 0.0, 0.0, 0.0]));
        assert!(plan.notice.is_none());
        assert_eq!(plan.route(), "hybrid");
        server.join().unwrap();
    }

    #[test]
    fn lexical_mode_skips_embedding_entirely() {
        let _g = EnvGuard::acquire();
        // 配置齐全且服务健康，但 lexical 模式不应发起请求。
        // 注意：若实现正确跳过 HTTP，假服务器的 accept() 会永远阻塞，
        // 因此这里不 join 服务器线程（detached，随进程退出）。
        let (addr, _server) = spawn_fake_server(
            r#"{"data":[{"index":0,"embedding":[1.0,0.0,0.0,0.0]}]}"#.to_string(),
        );
        unsafe {
            EnvGuard::set(T_URL, &format!("http://{addr}/v1/embeddings"));
            EnvGuard::set(T_MODEL, "test-model");
            EnvGuard::set(T_DIM, "4");
        }
        let dir = setup_dir_with_vectors(4);
        let index = SdsIndex::open_readonly(dir.path()).expect("打开索引不应失败");

        let plan = try_query_vector(&index, "查询", SearchMode::Lexical);
        assert!(plan.vector.is_none(), "lexical 模式不应生成查询向量");
        assert!(plan.notice.is_none());
        assert_eq!(plan.route(), "lexical");
    }

    // ── truncate_for_embedding ──

    #[test]
    fn cjk_overlong_is_truncated_at_limit_with_ellipsis() {
        let text = "记".repeat(1000); // 1000 token
        let out = truncate_for_embedding(&text, 480);
        assert!(
            out.ends_with('…'),
            "截断后应以 … 结尾: ...{}",
            &out[out.len() - 10..]
        );
        assert_eq!(out.chars().count(), 481, "480 个中文字符 + 省略号");
    }

    #[test]
    fn ascii_overlong_truncates_near_4_chars_per_token() {
        let text = "a".repeat(5000); // ≈1250 token
        let out = truncate_for_embedding(&text, 480);
        // 480 token × 4 字符/token = 1920 字符 + 省略号
        assert_eq!(out.chars().count(), 1921, "ASCII 截断点应在 1920 字符附近");
        assert!(out.ends_with('…'));
    }

    #[test]
    fn mixed_cjk_ascii_truncates_by_weighted_sum() {
        // 每组 "汉字abcd" = 1 + 4×0.25 = 2 token，共 400 组 = 800 token
        let group = "汉a";
        let text = group.repeat(400); // 每 2 字符 = 1.25 token
        let out = truncate_for_embedding(&text, 480);
        assert!(out.ends_with('…'));
        assert!(
            out.chars().count() < text.chars().count(),
            "混合文本超限应被截断"
        );
        // 手工核对：前 n 组累计 1.25n token ≤ 480 → n ≤ 384，输出 = 768 字符 + …
        assert_eq!(out.chars().count(), 769);
    }

    #[test]
    fn under_limit_text_returns_unchanged() {
        let zh = "短文本测试".to_string();
        assert_eq!(truncate_for_embedding(&zh, 480), zh);
        let en = "hello embedding world".to_string();
        assert_eq!(truncate_for_embedding(&en, 480), en);
        // 恰好等于上限也不截断
        let exact = "字".repeat(480);
        assert_eq!(truncate_for_embedding(&exact, 480), exact);
    }

    #[test]
    fn embedder_truncates_before_sending() {
        use std::io::{BufRead, BufReader, Read, Write};
        // 假服务器回显收到的 input 长度信息到错误里不可行，
        // 改为校验：请求体中的 input 应已被截断（用固定响应即可，
        // 这里通过捕获请求体断言）。
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            // 先读完整个头部，再按 Content-Length 精确读 body
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line
                    .to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(str::trim)
                {
                    content_length = v.parse().unwrap_or(0);
                }
            }
            let mut buf = vec![0u8; content_length];
            reader.read_exact(&mut buf).unwrap();
            let body = String::from_utf8_lossy(&buf).into_owned();
            let resp_body = r#"{"data":[{"index":0,"embedding":[1.0,0.0,0.0,0.0]}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
            body
        });

        let emb = HttpEmbedder::new(EmbedConfig {
            url: format!("http://{addr}/v1/embeddings"),
            model: "test-model".into(),
            dim: 4,
            max_tokens: 16,
        })
        .expect("构建 embedder 不应失败");

        let long_text = "记".repeat(1000);
        emb.embed(&[long_text]).expect("应成功");
        let received = server.join().unwrap();
        // 16 token → 16 个中文字符；转义后 JSON 里应恰好出现 16 个 记
        assert_eq!(
            received.matches('\u{8bb0}').count(),
            16,
            "发送前应截断到 max_tokens 对应的字符数"
        );
    }

    // ── EmbedConfig max_tokens 加载 ──

    #[test]
    fn max_tokens_defaults_to_480_and_env_overrides() {
        let _g = EnvGuard::acquire();
        unsafe {
            EnvGuard::set(T_URL, "http://env.example.com/v1/embeddings");
            EnvGuard::set(T_MODEL, "bge-small-zh-v1.5");
            EnvGuard::set(T_DIM, "512");
        }
        // 未设置 SDS_EMBED_MAX_TOKENS → 默认 480
        let cfg = EmbedConfig::load().expect("环境变量齐全时应加载成功");
        assert_eq!(cfg.max_tokens, 480, "缺省应为 480");

        // 合法 env 覆盖
        unsafe { EnvGuard::set(T_MAX_TOKENS, "256") };
        let cfg = EmbedConfig::load().expect("环境变量齐全时应加载成功");
        assert_eq!(cfg.max_tokens, 256);

        // 非法值回落默认 480（安全阀，不做强校验）
        unsafe { EnvGuard::set(T_MAX_TOKENS, "not-a-number") };
        let cfg = EmbedConfig::load().expect("max_tokens 非法不应导致整体失效");
        assert_eq!(cfg.max_tokens, 480, "非法 max_tokens 应回落 480");
        unsafe { EnvGuard::set(T_MAX_TOKENS, "0") };
        let cfg = EmbedConfig::load().expect("max_tokens=0 不应导致整体失效");
        assert_eq!(cfg.max_tokens, 480, "max_tokens=0 应回落 480");
    }

    #[test]
    fn file_max_tokens_loaded_when_valid() {
        let _g = EnvGuard::acquire();
        let tmp = tempfile::tempdir().expect("创建临时目录");
        let sds_dir = tmp.path().join(".sds");
        std::fs::create_dir_all(&sds_dir).expect("创建 .sds 目录不应失败");
        std::fs::write(
            sds_dir.join("embed.json"),
            r#"{"url":"http://file.example/v1","model":"file-model","dim":8,"max_tokens":300}"#,
        )
        .unwrap();
        unsafe { std::env::set_var("HOME", tmp.path()) };
        let cfg = EmbedConfig::load().expect("文件配置有效应加载成功");
        assert_eq!(cfg.max_tokens, 300);

        // 无 max_tokens 字段的旧版 embed.json 兼容
        let tmp2 = tempfile::tempdir().expect("创建临时目录");
        let sds_dir2 = tmp2.path().join(".sds");
        std::fs::create_dir_all(&sds_dir2).expect("创建 .sds 目录不应失败");
        std::fs::write(
            sds_dir2.join("embed.json"),
            r#"{"url":"http://file.example/v1","model":"file-model","dim":8}"#,
        )
        .unwrap();
        unsafe { std::env::set_var("HOME", tmp2.path()) };
        let cfg = EmbedConfig::load().expect("旧版配置应兼容");
        assert_eq!(cfg.max_tokens, 480, "旧版无字段时默认 480");
    }

    // 回环 URL 检测：本机 embedding 服务必须绕过系统代理
    #[test]
    fn test_it_loopback_001_detects_local_embedding_hosts() {
        assert!(is_loopback_url("http://127.0.0.1:8081/v1/embeddings"));
        assert!(is_loopback_url("http://localhost:8081/v1/embeddings"));
        assert!(is_loopback_url("http://[::1]:8081/v1/embeddings"));
        assert!(is_loopback_url("https://127.0.0.1/v1"));
        assert!(is_loopback_url("  http://127.0.0.1/v1")); // 前导空格
        // 非本机走代理路径
        assert!(!is_loopback_url("https://api.openai.com/v1"));
        assert!(!is_loopback_url("http://192.168.1.50/v1"));
        assert!(!is_loopback_url("http://0.0.0.0/v1")); // 监听地址不当本机
        assert!(!is_loopback_url(""));
    }
}
