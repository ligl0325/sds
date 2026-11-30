use sds::backfill::backfill;
use sds::embedding::{
    EmbedConfig, HttpEmbedder, SearchMode, format_vector_lines, try_query_vector,
};
use sds::index::{
    BatchOutcome, BatchStoreOptions, GC_MIN_AGE_SECS, SdsIndex, SdsWriter,
};
use sds::vector_store::VectorStore;
use std::path::PathBuf;

/// 闪搜 SDS — Smart Data Search: 轻量中文记忆 CLI 工具
#[derive(clap::Parser)]
#[command(name = "sds", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    Store {
        text: String,
        #[arg(long, default_value = "cli")]
        source: String,
        #[arg(long, default_value = "")]
        tags: String,
        #[arg(long = "type", default_value = "fact")]
        memory_type: String,
        #[arg(long, default_value_t = 50.0)]
        importance: f64,
        #[arg(long)]
        dedupe: bool,
        #[arg(long)]
        upsert_id: Option<u64>,
    },
    /// 回填记忆向量到旁车存储（支持断点续传）
    Embed {
        /// 每批发送给 embedding 服务的文本条数
        #[arg(long, default_value_t = 64)]
        batch_size: usize,
        /// 清空已有向量后全部重灌
        #[arg(long)]
        force: bool,
    },
    Search {
        query: String,
        #[arg(long, default_value_t = 10)]
        top: usize,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long)]
        source: Option<String>,
        /// 检索模式: auto=混合语义(需配置embedding), lexical=纯词法
        #[arg(long, value_parser = ["auto", "lexical"], default_value = "auto")]
        mode: String,
    },
    List {
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        source: Option<String>,
    },
    Delete {
        id: Option<u64>,
        #[arg(long)]
        source: Option<String>,
    },
    Status {
        #[arg(long)]
        json: bool,
    },
    Export {
        #[arg(long, default_value = "json")]
        format: String,
    },
    Compact,
    /// 批量写入（JSONL：每行一条记忆；每 N 行提交一次，避免每条一次 commit）
    StoreBatch {
        /// 文本来源默认值（行内 source 缺省时使用）
        #[arg(long, default_value = "cli")]
        source: String,
        /// 标签默认值（行内 tags 缺省时使用）
        #[arg(long, default_value = "")]
        tags: String,
        /// JSONL 文件路径；`-` 表示从标准输入读取
        #[arg(long, default_value = "-")]
        file: String,
        /// 每多少行提交一次（0 表示只在结束时提交一次）
        #[arg(long, default_value_t = 500)]
        commit_every: usize,
        /// 逐行输出 {line,id,outcome} 的 JSON
        #[arg(long)]
        json: bool,
    },
    /// 回收孤儿临时文件（.tmp*）与 tantivy 登记的垃圾文件
    Gc {
        /// 只统计不删除
        #[arg(long)]
        dry_run: bool,
        /// JSON 输出
        #[arg(long)]
        json: bool,
    },
    /// 导入目录下的所有 .md 文件到 sds（同 source+tags 覆盖旧版，文本未变则跳过）
    Import {
        /// 要导入的目录路径
        dir: String,
        /// 来源标签
        #[arg(long, default_value = "novel/星火燎原")]
        source: String,
        /// 标签（逗号分隔）
        #[arg(long, default_value = "小说,星火燎原")]
        tags: String,
    },
    /// 去重：同一 (source, tags) 只保留最新一条，删除历史旧版
    Dedupe {
        /// 只处理 source 包含该子串的条目
        #[arg(long)]
        source: Option<String>,
        /// 只统计不删除
        #[arg(long)]
        dry_run: bool,
    },
    /// 从兼容的 SQLite 数据库导入记忆
    Migrate {
        /// SQLite 数据库路径
        path: String,
    },
    /// 备份整个SDS数据目录
    Backup {
        /// 备份目标目录（必须不存在）
        destination: PathBuf,
    },
    /// 从备份目录恢复SDS数据
    Restore {
        /// 备份目录路径
        source: PathBuf,
        /// 恢复前后都执行完整索引校验
        #[arg(long)]
        verify: bool,
        /// 只预览：校验备份内容并显示会恢复多少条，不实际覆盖
        #[arg(long)]
        dry_run: bool,
    },
    /// 执行标准检索基准
    Benchmark {
        /// 基准查询
        #[arg(long, default_value = "Hermes")]
        query: String,
        /// 重复次数
        #[arg(long, default_value_t = 20)]
        repeat: usize,
        /// 每次返回条数
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// JSON输出
        #[arg(long)]
        json: bool,
    },
}

fn data_dir() -> anyhow::Result<PathBuf> {
    let dir = dirs::home_dir()
        .ok_or_else(|| anyhow::anyhow!("无法获取 home 目录"))?
        .join(".sds");
    Ok(dir)
}

fn ensure_dir(dir: &PathBuf) -> anyhow::Result<()> {
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn copy_tree(source: &std::path::Path, destination: &std::path::Path) -> anyhow::Result<()> {
    if destination.exists() {
        anyhow::bail!(
            "目标目录已存在，为避免覆盖请换一个路径: {}",
            destination.display()
        );
    }
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "sds.lock" || name == ".counter.tmp" || name == "schema_version.tmp" {
            continue;
        }
        let source_path = entry.path();
        let destination_path = destination.join(name);
        if source_path.is_dir() {
            copy_tree(&source_path, &destination_path)?;
        } else {
            std::fs::copy(source_path, destination_path)?;
        }
    }
    Ok(())
}

fn verify_backup(path: &std::path::Path) -> anyhow::Result<serde_json::Value> {
    if !path.join("tantivy_index/meta.json").exists() {
        anyhow::bail!("不是有效的SDS备份目录: {}", path.display());
    }
    let index = SdsIndex::open_readonly(path)?;
    let status = index.status();
    Ok(serde_json::json!({
        "memories": status.memories,
        "segments": status.segments,
        "files": status.files,
        "index_size": status.index_size,
        "schema_version": status.schema_version,
    }))
}

fn cmd_backup(index: &mut SdsWriter, destination: &std::path::Path) -> anyhow::Result<()> {
    if destination.starts_with(index.data_dir()) {
        anyhow::bail!("备份目标不能位于当前数据目录内部");
    }
    index.commit()?;
    copy_tree(index.data_dir(), destination)?;
    let report = verify_backup(destination)?;
    println!("✅ 备份完成: {}", destination.display());
    println!("   校验: {}", serde_json::to_string(&report)?);
    Ok(())
}

fn acquire_data_lock(data_dir: &std::path::Path) -> anyhow::Result<std::fs::File> {
    std::fs::create_dir_all(data_dir)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(data_dir.join("sds.lock"))?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .map_err(|_| anyhow::anyhow!("无法获取恢复锁，可能有其他写入进程正在使用"))?;
    Ok(lock)
}

fn cmd_restore(
    data_dir: &std::path::Path,
    source: &std::path::Path,
    verify: bool,
    dry_run: bool,
) -> anyhow::Result<()> {
    let source = source.canonicalize()?;
    let data_dir = data_dir
        .canonicalize()
        .unwrap_or_else(|_| data_dir.to_path_buf());
    if source.starts_with(&data_dir) {
        anyhow::bail!("备份源不能位于当前数据目录内部");
    }
    let before = verify_backup(&source)?;
    println!("📋 备份内容: {}", serde_json::to_string(&before)?);

    if dry_run {
        println!("🔍 dry-run 模式：仅预览，不覆盖当前数据");
        println!("   恢复后会替换: {}", data_dir.display());
        println!("   当前数据不会被修改");
        return Ok(());
    }

    if verify {
        println!("📋 恢复前校验: {}", serde_json::to_string(&before)?);
    }

    let _lock = acquire_data_lock(&data_dir)?;
    let staging = data_dir.with_file_name(".sds.restore-staging");
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    copy_tree(&source, &staging)?;
    let staged_report = verify_backup(&staging)?;

    let backup_dir = data_dir.with_file_name(format!(
        ".sds.pre-restore-{}",
        chrono::Utc::now().format("%Y%m%d_%H%M%S")
    ));
    std::fs::rename(&data_dir, &backup_dir)?;
    std::fs::rename(&staging, &data_dir)?;

    let after = verify_backup(&data_dir)?;
    if verify && staged_report != after {
        anyhow::bail!("恢复后校验结果与暂存备份不一致");
    }
    println!("✅ 恢复完成: {}", data_dir.display());
    println!("   恢复前: {}", serde_json::to_string(&before)?);
    println!("   恢复后: {}", serde_json::to_string(&after)?);
    println!("   原数据保留: {}", backup_dir.display());
    Ok(())
}

#[derive(serde::Serialize)]
struct BenchmarkReport {
    query: String,
    repeat: usize,
    top: usize,
    result_count: usize,
    min_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    max_ms: f64,
    avg_ms: f64,
    rss_kb: Option<u64>,
}

fn current_rss_kb() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    text.lines()
        .find(|line| line.starts_with("VmRSS:"))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse().ok())
}

fn cmd_benchmark(
    index: &SdsIndex,
    query: &str,
    repeat: usize,
    top: usize,
    json: bool,
) -> anyhow::Result<()> {
    let repeat = repeat.max(1);
    let _ = index.search(query, top, None, None)?;
    let mut samples = Vec::with_capacity(repeat);
    let mut result_count = 0;
    for _ in 0..repeat {
        let started = std::time::Instant::now();
        result_count = index.search(query, top, None, None)?.len();
        samples.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(f64::total_cmp);
    let p50 = samples[(samples.len() - 1) * 50 / 100];
    let p95 = samples[(samples.len() - 1) * 95 / 100];
    let report = BenchmarkReport {
        query: query.to_string(),
        repeat,
        top,
        result_count,
        min_ms: samples[0],
        p50_ms: p50,
        p95_ms: p95,
        max_ms: *samples.last().unwrap_or(&0.0),
        avg_ms: samples.iter().sum::<f64>() / samples.len() as f64,
        rss_kb: current_rss_kb(),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("📈 SDS Benchmark");
        println!("  query: {}", report.query);
        println!(
            "  repeat: {}  results: {}",
            report.repeat, report.result_count
        );
        println!("  min: {:.3}ms", report.min_ms);
        println!("  p50: {:.3}ms", report.p50_ms);
        println!("  p95: {:.3}ms", report.p95_ms);
        println!("  max: {:.3}ms", report.max_ms);
        println!("  avg: {:.3}ms", report.avg_ms);
        if let Some(rss) = report.rss_kb {
            println!("  RSS: {}KB", rss);
        }
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    use clap::Parser;
    let cli = Cli::parse();

    let sds_dir = data_dir()?;
    ensure_dir(&sds_dir)?;

    match &cli.command {
        Command::Store {
            text,
            source,
            tags,
            memory_type,
            importance,
            dedupe,
            upsert_id,
        } => {
            let mut writer = SdsWriter::open(&sds_dir)?;
            cmd_store(
                &mut writer,
                text,
                source,
                tags,
                StoreOptions {
                    memory_type,
                    importance: *importance,
                    dedupe: *dedupe,
                    upsert_id: *upsert_id,
                },
            )
        }
        Command::Embed { batch_size, force } => {
            let mut writer = SdsWriter::open(&sds_dir)?;
            cmd_embed(&mut writer, &sds_dir, *batch_size, *force)
        }
        Command::Search {
            query,
            top,
            json,
            tag,
            source,
            mode,
        } => {
            let index = SdsIndex::open_readonly(&sds_dir)?;
            cmd_search(
                &index,
                query,
                *top,
                *json,
                tag.as_deref(),
                source.as_deref(),
                mode,
            )
        }
        Command::List {
            limit,
            offset,
            json,
            source,
        } => {
            let index = SdsIndex::open_readonly(&sds_dir)?;
            cmd_list(&index, *limit, *offset, *json, source.as_deref())
        }
        Command::Delete { id, source } => {
            let mut writer = SdsWriter::open(&sds_dir)?;
            cmd_delete(&mut writer, *id, source.as_deref())
        }
        Command::Status { json } => {
            let index = SdsIndex::open_readonly(&sds_dir)?;
            cmd_status(&index, *json)
        }
        Command::Export { format } => {
            let index = SdsIndex::open_readonly(&sds_dir)?;
            cmd_export(&index, format)
        }
        Command::Compact => {
            let mut writer = SdsWriter::open(&sds_dir)?;
            cmd_compact(&mut writer)
        }
        Command::StoreBatch {
            source,
            tags,
            file,
            commit_every,
            json,
        } => {
            let mut writer = SdsWriter::open(&sds_dir)?;
            cmd_store_batch(&mut writer, source, tags, file, *commit_every, *json)
        }
        Command::Gc { dry_run, json } => {
            let mut writer = SdsWriter::open(&sds_dir)?;
            cmd_gc(&mut writer, *dry_run, *json)
        }
        Command::Import { dir, source, tags } => {
            let mut writer = SdsWriter::open(&sds_dir)?;
            cmd_import(&mut writer, dir, source, tags)
        }
        Command::Dedupe { source, dry_run } => {
            let mut writer = SdsWriter::open(&sds_dir)?;
            cmd_dedupe(&mut writer, source.as_deref(), *dry_run)
        }
        Command::Migrate { path } => {
            let mut writer = SdsWriter::open(&sds_dir)?;
            cmd_migrate_sqlite(&mut writer, path)
        }
        Command::Backup { destination } => {
            let mut writer = SdsWriter::open(&sds_dir)?;
            cmd_backup(&mut writer, destination)
        }
        Command::Restore {
            source,
            verify,
            dry_run,
        } => cmd_restore(&sds_dir, source, *verify, *dry_run),
        Command::Benchmark {
            query,
            repeat,
            top,
            json,
        } => {
            let index = SdsIndex::open_readonly(&sds_dir)?;
            cmd_benchmark(&index, query, *repeat, *top, *json)
        }
    }
}

fn fmt_ts(ts: f64) -> String {
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn truncate(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() > max_chars {
        let s: String = chars[..max_chars].iter().collect();
        format!("{}...", s)
    } else {
        text.to_string()
    }
}

// ── 命令实现 ──

fn cmd_embed(
    writer: &mut SdsWriter,
    data_dir: &std::path::Path,
    batch_size: usize,
    force: bool,
) -> anyhow::Result<()> {
    let Some(cfg) = EmbedConfig::load() else {
        anyhow::bail!(
            "未配置 embedding 端点。请设置 SDS_EMBED_URL/SDS_EMBED_MODEL/SDS_EMBED_DIM 或创建 ~/.sds/embed.json"
        );
    };

    let memories: Vec<(u64, String)> = writer.all()?.into_iter().map(|m| (m.id, m.text)).collect();

    let mut vs = match VectorStore::open(data_dir)? {
        Some(vs) => {
            if vs.dim() != cfg.dim {
                if !force && vs.stats().0 > 0 {
                    anyhow::bail!(
                        "现有向量维度 {} 与配置维度 {} 不一致。如需按新维度重灌，请使用 --force（将清空全部已有向量）",
                        vs.dim(),
                        cfg.dim
                    );
                }
                // 维度不符：无论 force 与否都重建为配置维度（空库无损失）
                VectorStore::new(cfg.dim)
            } else {
                vs
            }
        }
        None => VectorStore::new(cfg.dim),
    };

    let embedder = HttpEmbedder::new(cfg)?;
    let stats = backfill(&mut vs, &memories, &embedder, batch_size, force)?;
    vs.save(data_dir)?;

    println!(
        "完成: {} 条向量, 跳过 {} ({} 批失败)",
        stats.embedded,
        stats.skipped,
        stats.failed_batches.len()
    );
    for batch in &stats.failed_batches {
        println!(
            "失败批次: id {}..{}（共 {} 条）",
            batch.first().unwrap_or(&0),
            batch.last().unwrap_or(&0),
            batch.len()
        );
    }
    Ok(())
}

struct StoreOptions<'a> {
    memory_type: &'a str,
    importance: f64,
    dedupe: bool,
    upsert_id: Option<u64>,
}

fn cmd_store(
    index: &mut SdsWriter,
    text: &str,
    source: &str,
    tags: &str,
    options: StoreOptions<'_>,
) -> anyhow::Result<()> {
    let mem = if let Some(id) = options.upsert_id {
        index.replace(
            id,
            text,
            source,
            tags,
            options.memory_type,
            options.importance,
        )?
    } else {
        index.store_with_options(
            text,
            source,
            tags,
            options.memory_type,
            options.importance,
            options.dedupe,
        )?
    };
    println!("✅ 已存储 (id={})  |  {}", mem.id, fmt_ts(mem.created_at));
    println!("   text:   {}", mem.text);
    println!("   source: {}", mem.source);
    println!("   tags:   {}", mem.tags);
    println!("   type:   {}", mem.memory_type);
    println!("   score:  {:.1}", mem.importance);
    Ok(())
}

fn cmd_search(
    index: &SdsIndex,
    query: &str,
    top: usize,
    json: bool,
    tag: Option<&str>,
    source: Option<&str>,
    mode: &str,
) -> anyhow::Result<()> {
    if query.trim().is_empty() {
        return Err(anyhow::anyhow!("查询不能为空"));
    }

    // auto 模式：尝试为查询生成向量；任何一步失败都降级为纯词法（共享逻辑见
    // sds::embedding::try_query_vector，与 MCP server 保持同一实现）。
    let mode = SearchMode::parse(mode).unwrap_or(SearchMode::Auto);
    let plan = try_query_vector(index, query, mode);
    if let Some(notice) = &plan.notice {
        eprintln!("{notice}");
    }

    let results = match plan.vector.as_deref() {
        Some(query_vector) => {
            index.search_with_vector(query, top, tag, source, Some(query_vector))?
        }
        None => index.search(query, top, tag, source)?,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&results)?);
    } else if results.is_empty() {
        println!("🔍 {}\n   无匹配结果", query);
    } else {
        let mut filter_info = String::new();
        if let Some(t) = tag {
            filter_info += &format!(" | tag={}", t);
        }
        if let Some(s) = source {
            filter_info += &format!(" | source={}", s);
        }
        println!("🔍 {}{}\n{}", query, filter_info, "=".repeat(60));
        for mem in &results {
            let score = mem.score.unwrap_or(0.0);
            let preview = truncate(&mem.text, 150);
            println!(
                "\n  [{:4}]  得分: {:.2}  |  {}  |  source={}  |  tags={}",
                mem.id,
                score,
                fmt_ts(mem.created_at),
                mem.source,
                mem.tags
            );
            println!("         {}", preview);
        }
    }
    Ok(())
}

fn cmd_list(
    index: &SdsIndex,
    limit: usize,
    offset: usize,
    json: bool,
    source: Option<&str>,
) -> anyhow::Result<()> {
    let results = index.list(limit, offset, source)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&results)?);
    } else if results.is_empty() {
        println!("📭 暂无记忆");
    } else {
        let filter_info = source
            .map(|s| format!(" | source={}", s))
            .unwrap_or_default();
        println!(
            "📋 最近 {} 条记忆 (offset={}){}",
            limit, offset, filter_info
        );
        println!("{}", "=".repeat(60));
        for mem in &results {
            let preview = truncate(&mem.text, 100);
            println!(
                "  [{:4}] {}  source={}  tags={}  {}",
                mem.id,
                fmt_ts(mem.created_at),
                mem.source,
                mem.tags,
                preview
            );
        }
    }
    Ok(())
}

fn cmd_delete(index: &mut SdsWriter, id: Option<u64>, source: Option<&str>) -> anyhow::Result<()> {
    match (id, source) {
        (Some(id), None) => {
            if index.delete(id)? {
                println!("✅ 已删除 id={}", id);
            } else {
                println!("❌ 未找到 id={}", id);
            }
        }
        (None, Some(src)) => {
            let count = index.delete_by_source(src)?;
            if count > 0 {
                println!("✅ 已删除 {} 条 source={} 的记录", count, src);
            } else {
                println!("❌ 未找到 source={} 的记录", src);
            }
        }
        (Some(_), Some(_)) => {
            println!("❌ 不能同时指定 id 和 --source");
        }
        (None, None) => {
            println!("❌ 请指定要删除的 id 或 --source");
        }
    }
    Ok(())
}

fn cmd_status(index: &SdsIndex, json: bool) -> anyhow::Result<()> {
    let status = index.status();
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        println!("📊 闪搜 SDS 状态\n{}", "=".repeat(30));
        println!("  记忆: {} 条", status.memories);
        println!("  索引: {}", status.index_size);
        println!("  Segment: {}", status.segments);
        println!("  文件: {}", status.files);
        println!("  碎片率: {:.4}%", status.fragmentation_rate);
        println!("  Schema: v{}", status.schema_version);
        println!("  路径: {}", status.index_path);
        println!("  引擎: Tantivy + jieba 中文分词 (无需 GPU)");
        // 向量旁车 / embedding 配置：按需显示，两者皆无则不占行
        let vector_stats = index.vector_stats();
        let embed_info = EmbedConfig::load().map(|cfg| (cfg.url.clone(), cfg.model.clone()));
        let vector_lines = format_vector_lines(
            vector_stats,
            embed_info
                .as_ref()
                .map(|(url, model)| (url.as_str(), model.as_str())),
        );
        for line in vector_lines.lines() {
            println!("  {line}");
        }
    }
    Ok(())
}

fn cmd_export(index: &SdsIndex, format: &str) -> anyhow::Result<()> {
    let results = index.all()?;
    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&results)?),
        "csv" => {
            let mut writer = csv::Writer::from_writer(std::io::stdout());
            writer.write_record(["id", "text", "source", "tags", "created_at"])?;
            for memory in &results {
                writer.serialize((
                    memory.id,
                    &memory.text,
                    &memory.source,
                    &memory.tags,
                    memory.created_at,
                ))?;
            }
            writer.flush()?;
        }
        _ => {
            return Err(anyhow::anyhow!(
                "不支持的格式: {}（支持 json / csv）",
                format
            ));
        }
    }
    Ok(())
}

fn cmd_compact(index: &mut SdsWriter) -> anyhow::Result<()> {
    let stats = index.compact()?;
    let segment_pct = stats
        .segments_before
        .saturating_sub(stats.segments_after)
        .saturating_mul(100)
        .checked_div(stats.segments_before)
        .unwrap_or(0);
    let file_pct = stats
        .files_before
        .saturating_sub(stats.files_after)
        .saturating_mul(100)
        .checked_div(stats.files_before)
        .unwrap_or(0);
    println!("✅ 索引合并完成");
    println!(
        "   Segment:  {} → {}  (-{}%)",
        stats.segments_before, stats.segments_after, segment_pct
    );
    println!(
        "   文件:     {} → {}  (-{}%)",
        stats.files_before, stats.files_after, file_pct
    );
    println!("   索引:     {} → {}", stats.size_before, stats.size_after);
    println!("   文档:     {}", stats.memories);
    println!("   合并批次: {}", stats.merge_operations);
    println!("   耗时:     {:.2}s", stats.elapsed_ms as f64 / 1000.0);
    Ok(())
}

/// 导入目录下的所有 .md 文件
fn cmd_import(index: &mut SdsWriter, dir: &str, source: &str, tags: &str) -> anyhow::Result<()> {
    let base = dir.replace("~", &dirs::home_dir().unwrap().to_string_lossy());
    let base_path = std::path::Path::new(&base);
    if !base_path.exists() {
        return Err(anyhow::anyhow!("目录不存在: {}", base));
    }

    let mut entries: Vec<_> = Vec::new();
    collect_md_files(base_path, &mut entries)?;
    let total = entries.len();
    if total == 0 {
        eprintln!("⚠️ 目录中无 .md 文件: {}", base);
        return Ok(());
    }

    eprintln!("📋 找到 {} 个 .md 文件，开始导入...", total);

    // upsert 语义：同一 (source, 完整 tags) 视为同一条记忆——
    // 文本未变则跳过（幂等）；变了先删旧版再写新版，避免历史版本堆积。
    let mut existing: std::collections::HashMap<String, Vec<(u64, String)>> =
        std::collections::HashMap::new();
    for memory in index.export_all()? {
        if memory.source == source {
            existing
                .entry(memory.tags)
                .or_default()
                .push((memory.id, memory.text));
        }
    }

    let mut inserted = 0u64;
    let mut updated = 0u64;
    let mut skipped = 0u64;
    let mut processed = 0u64;
    for entry in &entries {
        let content = std::fs::read_to_string(entry)?;
        // 取文件名（不含扩展名）作为额外 tag
        let file_tag = entry.file_stem().unwrap().to_string_lossy();
        let full_tags = format!("{},{}", tags, file_tag);

        if let Some(old) = existing.get(&full_tags) {
            if old.iter().any(|(_, text)| text == &content) {
                skipped += 1;
                processed += 1;
                if processed.is_multiple_of(100) {
                    eprint!("  已处理: {} / {} ...\r", processed, total);
                }
                continue;
            }
            let ids: Vec<u64> = old.iter().map(|(id, _)| *id).collect();
            index.delete_ids(&ids)?;
            updated += 1;
        } else {
            inserted += 1;
        }
        index.batch_store(&content, source, &full_tags)?;
        processed += 1;
        if processed.is_multiple_of(100) {
            eprint!("  已处理: {} / {} ...\r", processed, total);
        }
    }

    index.commit()?;
    eprintln!("  已处理: {} / {} ", processed, total);
    println!(
        "✅ 导入完成: 新增 {} / 更新 {} / 未变跳过 {}（source={}, tags={}）",
        inserted, updated, skipped, source, tags
    );
    Ok(())
}

/// 去重：同一 (source, tags) 只保留最新一条。
fn cmd_dedupe(index: &mut SdsWriter, source: Option<&str>, dry_run: bool) -> anyhow::Result<()> {
    let stats = index.dedupe_keep_newest(source, dry_run)?;
    if dry_run {
        println!("🔍 去重预演（每个 (source, tags) 保留最新一条）");
        println!("   分组键:     {}", stats.keys);
        println!("   重复键:     {}", stats.duplicate_keys);
        println!("   可删旧条目: {}", stats.pending_removal);
        return Ok(());
    }
    println!("✅ 去重完成");
    println!("   分组键:     {}", stats.keys);
    println!("   重复键:     {}", stats.duplicate_keys);
    println!("   已删旧条目: {}", stats.removed);
    println!("   提示: 删除后段数会上升，建议再跑一次 `sds compact`");
    Ok(())
}

fn collect_md_files(
    dir: &std::path::Path,
    files: &mut Vec<std::path::PathBuf>,
) -> std::io::Result<()> {
    if dir.is_dir() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                collect_md_files(&path, files)?;
            } else if let Some(ext) = path.extension() {
                let ext = ext.to_string_lossy().to_lowercase();
                if ext == "md" || ext == "txt" {
                    // 跳过 Syncthing 同步冲突文件
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.contains(".sync-conflict") {
                        continue;
                    }
                    files.push(path);
                }
            }
        }
    }
    Ok(())
}

// ── migrate 命令 ──

fn auto_map_tags(source: &str) -> String {
    if source.starts_with("github") {
        let parts: Vec<&str> = source.split('/').collect();
        if parts.len() >= 2 {
            return format!("github,{},调研", parts[1]);
        }
        return "github,调研".to_string();
    }
    if source == "cli" {
        return "cli,杂项".to_string();
    }
    let prefix = source.split('/').next().unwrap_or(source);
    format!("{},misc", prefix)
}

fn cmd_migrate_sqlite(index: &mut SdsWriter, path: &str) -> anyhow::Result<()> {
    let py_path = path.replace("~", &dirs::home_dir().unwrap().to_string_lossy());
    if !std::path::Path::new(&py_path).exists() {
        eprint!("Python 版数据库不存在: {}", py_path);
        eprint!("跳过迁移");
        return Ok(());
    }
    let conn = rusqlite::Connection::open(&py_path)?;
    let mut stmt = conn.prepare("SELECT id, text, source, created_at FROM memories ORDER BY id")?;
    let existing_max = index.max_id()?;
    let mut count = 0u64;
    let mut max_id = existing_max;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, u64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, f64>(3)?,
        ))
    })?;
    for row in rows {
        let (id, text, source, _created_at) = row?;
        if id <= existing_max {
            continue;
        }
        index.batch_store(&text, &source, &auto_map_tags(&source))?;
        if id > max_id {
            max_id = id;
        }
        count += 1;
    }
    if count > 0 {
        index.commit()?;
        index.set_counter(max_id)?;
    }
    println!("✅ 迁移完成: {} 条记忆 (max_id={})", count, max_id);
    Ok(())
}


/// JSONL 的一行；缺省字段回落到 CLI 参数。
#[derive(serde::Deserialize)]
struct BatchLine {
    text: Option<String>,
    source: Option<String>,
    tags: Option<String>,
    memory_type: Option<String>,
    importance: Option<f64>,
    dedupe: Option<bool>,
    upsert_id: Option<u64>,
}

/// 批量写入：逐行读取 JSONL，每 `commit_every` 行提交一次。
///
/// 出错即停（返回非零），已提交的前缀保留——streaming 语义，见 `--help`。
fn cmd_store_batch(
    index: &mut SdsWriter,
    cli_source: &str,
    cli_tags: &str,
    file: &str,
    commit_every: usize,
    json: bool,
) -> anyhow::Result<()> {
    use std::io::BufRead;

    let reader: Box<dyn BufRead> = if file == "-" {
        Box::new(std::io::stdin().lock())
    } else {
        let path = file.replace("~", &dirs::home_dir().unwrap().to_string_lossy());
        let handle = std::fs::File::open(&path)
            .map_err(|err| anyhow::anyhow!("无法打开 {path}: {err}"))?;
        Box::new(std::io::BufReader::new(handle))
    };

    let mut inserted = 0usize;
    let mut skipped = 0usize;
    let mut replaced = 0usize;
    let mut batches = 0usize;
    let mut pending = 0usize;

    for (offset, line) in reader.lines().enumerate() {
        let lineno = offset + 1;
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let parsed: BatchLine = serde_json::from_str(&line)
            .map_err(|err| anyhow::anyhow!("第 {lineno} 行不是合法 JSON：{err}"))?;
        let text = parsed.text.unwrap_or_default();
        if text.trim().is_empty() {
            anyhow::bail!("第 {lineno} 行 text 为空");
        }
        let source = parsed
            .source
            .unwrap_or_else(|| cli_source.to_string());
        let tags = parsed.tags.unwrap_or_else(|| cli_tags.to_string());
        let opts = BatchStoreOptions {
            memory_type: parsed.memory_type.as_deref().unwrap_or("fact"),
            importance: parsed.importance.unwrap_or(50.0),
            dedupe: parsed.dedupe.unwrap_or(false),
            upsert_id: parsed.upsert_id,
        };

        let outcome = index
            .batch_store_with_options(&text, &source, &tags, &opts)
            .map_err(|err| anyhow::anyhow!("第 {lineno} 行写入失败：{err}"))?;
        match &outcome {
            BatchOutcome::Inserted(_) => inserted += 1,
            BatchOutcome::Skipped(_) => skipped += 1,
            BatchOutcome::Replaced(_) => replaced += 1,
        }
        if json {
            println!(
                "{{\"line\":{},\"id\":{},\"outcome\":\"{}\"}}",
                lineno,
                outcome.memory().id,
                outcome.kind()
            );
        }

        pending += 1;
        if commit_every > 0 && pending >= commit_every {
            index.commit()?;
            batches += 1;
            pending = 0;
        }
    }
    if pending > 0 {
        index.commit()?;
        batches += 1;
    }

    println!(
        "✅ 批量写入完成: 新增 {} / 跳过 {} / 覆盖 {} / 提交 {} 批",
        inserted, skipped, replaced, batches
    );
    Ok(())
}

/// 回收孤儿临时文件。
fn cmd_gc(index: &mut SdsWriter, dry_run: bool, json: bool) -> anyhow::Result<()> {
    let stats = index.gc(dry_run, std::time::Duration::from_secs(GC_MIN_AGE_SECS))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&stats)?);
        return Ok(());
    }
    let mb = |bytes: u64| bytes as f64 / 1048576.0;
    println!("🧹 临时文件回收{}", if dry_run { "（预演）" } else { "" });
    println!(
        "   tantivy 登记回收: {} 个文件",
        stats.gc_collected
    );
    println!(
        "   兜底扫描 .tmp*: {} 个文件 / {:.1} MB",
        stats.swept_files,
        mb(stats.swept_bytes)
    );
    println!(
        "   剩余 .tmp*: {} 个 / {:.1} MB",
        stats.remaining_tmp_files,
        mb(stats.remaining_tmp_bytes)
    );
    if dry_run {
        println!("   （预演模式未删除任何文件，去掉 --dry-run 执行）");
    }
    Ok(())
}
