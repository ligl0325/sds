//! Embedding 配置与 OpenAI 兼容 HTTP embedder。
//!
//! 配置来源（优先级从高到低）：
//! 1. 环境变量 `SDS_EMBED_URL` / `SDS_EMBED_MODEL` / `SDS_EMBED_DIM`
//! 2. `~/.sds/embed.json`，格式 `{"url":..., "model":..., "dim":512}`
//!
//! 两者皆缺、或 dim 解析失败/为 0 时返回 `None`（视为未配置语义检索）。

use anyhow::{Context, bail};
use serde::Deserialize;

const ENV_URL: &str = "SDS_EMBED_URL";
const ENV_MODEL: &str = "SDS_EMBED_MODEL";
const ENV_DIM: &str = "SDS_EMBED_DIM";

/// Embedding 服务配置。
#[derive(Debug, Clone)]
pub struct EmbedConfig {
    pub url: String,
    pub model: String,
    pub dim: usize,
}

#[derive(Debug, Deserialize)]
struct EmbedConfigFile {
    url: String,
    model: String,
    dim: usize,
}

impl EmbedConfig {
    /// 加载配置：环境变量优先，其次 `~/.sds/embed.json`；无有效配置返回 None。
    pub fn load() -> Option<Self> {
        // 1) 环境变量
        if let (Some(url), Some(model)) =
            (std::env::var(ENV_URL).ok(), std::env::var(ENV_MODEL).ok())
        {
            if let Ok(dim) = std::env::var(ENV_DIM)
                .ok()
                .unwrap_or_default()
                .parse::<usize>()
            {
                return Self::validate(url, model, dim);
            }
            // 环境变量存在但 dim 无效 → 继续尝试文件配置
        }

        // 2) ~/.sds/embed.json
        let home = dirs::home_dir()?;
        let path = home.join(".sds").join("embed.json");
        let raw = std::fs::read_to_string(path).ok()?;
        let file: EmbedConfigFile = serde_json::from_str(&raw).ok()?;
        Self::validate(file.url, file.model, file.dim)
    }

    /// 校验并构造配置；dim 为 0 视为无效。
    fn validate(url: String, model: String, dim: usize) -> Option<Self> {
        if dim == 0 || url.is_empty() || model.is_empty() {
            return None;
        }
        Some(Self { url, model, dim })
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
    #[allow(dead_code)]
    index: usize,
    embedding: Vec<f32>,
}

impl HttpEmbedder {
    pub fn new(cfg: EmbedConfig) -> Self {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(3))
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("构建 reqwest blocking client 不应失败");
        Self { cfg, client }
    }
}

impl Embedder for HttpEmbedder {
    fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        let body = EmbedRequest {
            model: &self.cfg.model,
            input: texts,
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
        }
        Ok(resp.data.into_iter().map(|d| d.embedding).collect())
    }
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

    /// 持有期间独占环境变量；Drop 时清理 SDS_EMBED_* 并恢复 HOME。
    struct EnvGuard {
        orig_home: Option<String>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn acquire() -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let orig_home = std::env::var("HOME").ok();
            for k in [T_URL, T_MODEL, T_DIM] {
                unsafe { std::env::remove_var(k) };
            }
            Self {
                orig_home,
                _lock: lock,
            }
        }

        unsafe fn set(key: &str, val: &str) {
            std::env::set_var(key, val);
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for k in [T_URL, T_MODEL, T_DIM] {
                unsafe { std::env::remove_var(k) };
            }
            if let Some(home) = &self.orig_home {
                unsafe { std::env::set_var("HOME", home) };
            }
        }
    }

    #[test]
    fn env_vars_take_priority_over_file() {
        let g = EnvGuard::acquire();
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
        let g = EnvGuard::acquire();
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
        let g = EnvGuard::acquire();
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
        use std::io::{BufRead, BufReader, Read, Write};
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
        };
        let emb = HttpEmbedder::new(cfg);
        let err = emb
            .embed(&["你好".to_string()])
            .err()
            .expect("维度不符应报错");
        assert!(err.to_string().contains("维度"), "错误应提及维度: {err}");
        server.join().unwrap();
    }
}
