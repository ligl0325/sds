use std::fs::{File, OpenOptions};
use std::io::Write;
use std::ops::Deref;
use std::path::{Path, PathBuf};

use crate::metadata::{MemoryMeta, MetadataStore, text_hash};
use crate::vector_store::VectorStore;
use cang_jie::CangJieTokenizer;
use fs2::FileExt;
use tantivy::index::SegmentId;
use tantivy::indexer::NoMergePolicy;
use tantivy::query::{AllQuery, BooleanQuery, EmptyQuery, Occur, QueryParser, TermQuery};
use tantivy::schema::*;
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument};

const COUNTER_FILE: &str = "counter";
const INDEX_DIR: &str = "tantivy_index";
const LOCK_FILE: &str = "sds.lock";
const SCHEMA_VERSION_FILE: &str = "schema_version";
const CURRENT_SCHEMA_VERSION: u32 = 1;
const WRITER_MEMORY_BUDGET: usize = 50_000_000;
const COMPACT_MERGE_BATCH_SIZE: usize = 64;
const AUTO_COMPACT_SEGMENT_THRESHOLD: usize = 32;
/// 一次自动归并最多合并多少个「最小段」：只碰小段，给单次写入的尾延迟定上界。
const AUTO_COMPACT_MERGE_TAKE: usize = 8;
/// 一次提交里最多做几轮自动归并，避免把多轮合并的耗时堆进一次调用。
const AUTO_COMPACT_MAX_ROUNDS: usize = 2;
/// 单次布尔删除查询的最大子句数（tantivy 默认上限 1024，留足余量）。
const BOOL_QUERY_CHUNK: usize = 500;
/// 查询词长度上限（字符）。
///
/// 无空格的中文查询会被 tantivy 解析成**短语查询**，短语越长越慢：
/// 压测里 8000 字（约 4000 词）要 ~3 s，128 字已远超正常检索所需。
pub const MAX_QUERY_CHARS: usize = 128;

/// 把查询词截到 `MAX_QUERY_CHARS` 个字符以内（按字符截，不切坏 UTF-8）。
pub fn clamp_query(query: &str) -> &str {
    match query.char_indices().nth(MAX_QUERY_CHARS) {
        Some((idx, _)) => &query[..idx],
        None => query,
    }
}

/// `id` 字段名（schema 里是 u64 FAST|STORED，fast field 列按名字取）。
const ID_FIELD_NAME: &str = "id";
/// `gc` 默认可回收的最小文件年龄（秒）：留出余量，避免误删活跃 writer 的临时文件。
pub const GC_MIN_AGE_SECS: u64 = 600;

#[derive(serde::Serialize, serde::Deserialize, Debug, Default)]
pub struct Memory {
    pub id: u64,
    pub text: String,
    pub source: String,
    pub tags: String,
    pub created_at: f64,
    pub score: Option<f64>,
    pub memory_type: String,
    pub importance: f64,
}

/// RRF 融合常数 k：rank 从 0 计，贡献 1/(k+rank)。
const RRF_K: f64 = 60.0;

/// 只读索引句柄：不创建 IndexWriter，也不获取独占锁。
pub struct SdsIndex {
    index: Index,
    fields: SdsFields,
    reader: IndexReader,
    data_dir: PathBuf,
    schema_version: u32,
    metadata: MetadataStore,
    /// 向量旁车；None 表示数据目录无 vectors.bin（纯词法模式）。
    vectors: Option<VectorStore>,
}

/// 批量写入选项：语义同 `store_with_options`，但由调用方控制提交时机。
#[derive(Debug, Clone)]
pub struct BatchStoreOptions<'a> {
    pub memory_type: &'a str,
    pub importance: f64,
    pub dedupe: bool,
    pub upsert_id: Option<u64>,
}

impl Default for BatchStoreOptions<'_> {
    fn default() -> Self {
        Self {
            memory_type: "fact",
            importance: 50.0,
            dedupe: false,
            upsert_id: None,
        }
    }
}

/// 单条批量写入的结果。
#[derive(Debug)]
pub enum BatchOutcome {
    /// 新写入
    Inserted(Memory),
    /// 命中同文本（dedupe），未写入
    Skipped(Memory),
    /// 按 upsert_id 覆盖
    Replaced(Memory),
}

impl BatchOutcome {
    pub fn memory(&self) -> &Memory {
        match self {
            BatchOutcome::Inserted(memory)
            | BatchOutcome::Skipped(memory)
            | BatchOutcome::Replaced(memory) => memory,
        }
    }

    /// 结果类型名，供 CLI JSON 输出。
    pub fn kind(&self) -> &'static str {
        match self {
            BatchOutcome::Inserted(_) => "inserted",
            BatchOutcome::Skipped(_) => "skipped",
            BatchOutcome::Replaced(_) => "replaced",
        }
    }
}

/// 写入索引句柄：持有进程级文件锁和 Tantivy IndexWriter。
pub struct SdsWriter {
    index: SdsIndex,
    writer: IndexWriter,
    _lock_file: File,
}

struct SdsFields {
    id: Field,
    text: Field,
    text_lower: Field,
    source: Field,
    tags: Field,
    created_at: Field,
}

fn jieba_text_option() -> TextOptions {
    TextOptions::default().set_stored().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("cang_jie")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions)
            .set_fieldnorms(true),
    )
}

fn build_schema() -> Schema {
    let mut builder = Schema::builder();
    builder.add_u64_field("id", FAST | STORED);
    builder.add_text_field("text", STRING | STORED);
    builder.add_text_field("text_lower", jieba_text_option());
    builder.add_text_field("source", jieba_text_option());
    builder.add_text_field("tags", jieba_text_option());
    builder.add_f64_field("created_at", FAST | STORED);
    builder.build()
}

fn parse_query_with_literal_fallback(
    parser: &QueryParser,
    input: &str,
) -> anyhow::Result<Box<dyn tantivy::query::Query>> {
    if !input.chars().any(char::is_alphanumeric) {
        return Ok(Box::new(EmptyQuery));
    }

    if let Ok(query) = parser.parse_query(input) {
        return Ok(query);
    }

    // 保留正常AND/OR/短语语法；只有语法错误时才退化为安全字面量短语。
    let escaped = input.replace('\\', "\\\\").replace('"', "\\\"");
    let quoted = format!("\"{escaped}\"");
    if let Ok(query) = parser.parse_query(&quoted) {
        return Ok(query);
    }

    // 纯标点可能无法产生词元；lenient解析保证查询请求不因用户文本崩溃。
    Ok(parser.parse_query_lenient(input).0)
}

fn read_schema_version(data_dir: &Path) -> anyhow::Result<u32> {
    let path = data_dir.join(SCHEMA_VERSION_FILE);
    if !path.exists() {
        return Ok(CURRENT_SCHEMA_VERSION);
    }
    let version = std::fs::read_to_string(path)?.trim().parse::<u32>()?;
    if version > CURRENT_SCHEMA_VERSION {
        anyhow::bail!(
            "索引Schema版本 {} 高于当前程序支持的版本 {}，请升级SDS",
            version,
            CURRENT_SCHEMA_VERSION
        );
    }
    Ok(version)
}

pub(crate) fn atomic_write(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    let temporary_path = path.with_extension("tmp");
    {
        let mut temporary = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temporary_path)?;
        temporary.write_all(content)?;
        temporary.sync_all()?;
    }
    std::fs::rename(temporary_path, path)?;
    Ok(())
}

fn open_or_create_index(data_dir: &Path) -> anyhow::Result<Index> {
    let index_dir = data_dir.join(INDEX_DIR);
    std::fs::create_dir_all(&index_dir)?;

    let index = if index_dir.join("meta.json").exists() {
        Index::open_in_dir(&index_dir)?
    } else {
        match Index::create_in_dir(&index_dir, build_schema()) {
            Ok(index) => index,
            // 多个首次只读进程可能同时判断 meta.json 不存在；输掉创建竞态的进程改为打开。
            Err(create_error) => Index::open_in_dir(&index_dir).map_err(|open_error| {
                anyhow::anyhow!("创建索引失败: {create_error}; 随后打开索引也失败: {open_error}")
            })?,
        }
    };

    index
        .tokenizers()
        .register("cang_jie", CangJieTokenizer::default());
    Ok(index)
}

impl SdsIndex {
    pub fn open_readonly(data_dir: &Path) -> anyhow::Result<Self> {
        let index = open_or_create_index(data_dir)?;
        let schema_version = read_schema_version(data_dir)?;
        let metadata = MetadataStore::open(data_dir)?;
        let schema = index.schema();
        let fields = SdsFields {
            id: schema.get_field("id")?,
            text: schema.get_field("text")?,
            text_lower: schema.get_field("text_lower")?,
            source: schema.get_field("source")?,
            tags: schema.get_field("tags")?,
            created_at: schema.get_field("created_at")?,
        };
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::OnCommitWithDelay)
            .try_into()?;
        let vectors = VectorStore::open(data_dir)?;

        Ok(Self {
            index,
            fields,
            reader,
            data_dir: data_dir.to_path_buf(),
            schema_version,
            metadata,
            vectors,
        })
    }

    pub fn search(
        &self,
        query: &str,
        top_k: usize,
        tag: Option<&str>,
        source: Option<&str>,
    ) -> anyhow::Result<Vec<Memory>> {
        self.search_with_vector(query, top_k, tag, source, None)
    }

    /// 混合检索入口：词法路径照旧；当向量旁车存在且调用方传入查询向量时，
    /// 追加语义召回并做 RRF 融合，否则行为与纯词法完全一致。
    pub fn search_with_vector(
        &self,
        query: &str,
        top_k: usize,
        tag: Option<&str>,
        source: Option<&str>,
        query_vector: Option<&[f32]>,
    ) -> anyhow::Result<Vec<Memory>> {
        use tantivy::collector::TopDocs;

        let searcher = self.reader.searcher();
        let mut sub_queries: Vec<(Box<dyn tantivy::query::Query>, Occur)> = Vec::new();

        let text_parser = QueryParser::for_index(&self.index, vec![self.fields.text_lower]);
        let query_lower = query.to_lowercase();
        sub_queries.push((
            parse_query_with_literal_fallback(&text_parser, clamp_query(&query_lower))?,
            Occur::Must,
        ));

        if let Some(tag) = tag {
            let parser = QueryParser::for_index(&self.index, vec![self.fields.tags]);
            sub_queries.push((
                parse_query_with_literal_fallback(&parser, tag)?,
                Occur::Must,
            ));
        }
        if let Some(source) = source {
            let parser = QueryParser::for_index(&self.index, vec![self.fields.source]);
            sub_queries.push((
                parse_query_with_literal_fallback(&parser, source)?,
                Occur::Must,
            ));
        }

        let query = if sub_queries.len() == 1 {
            sub_queries.pop().expect("查询列表非空").0
        } else {
            let ordered = sub_queries
                .into_iter()
                .map(|(query, occur)| (occur, query))
                .collect();
            Box::new(BooleanQuery::new(ordered))
        };

        let candidate_limit = top_k.max(1).saturating_mul(5).min(100);
        let top_docs = searcher.search(
            &query,
            &TopDocs::with_limit(candidate_limit).order_by_score(),
        )?;
        let mut results = self.build_memory_list(&top_docs)?;
        self.rerank_memory_list(&mut results);

        match (self.vectors.as_ref(), query_vector) {
            (Some(_), Some(q_vec)) => {
                let semantic = self.semantic_search(q_vec, top_k.max(1), tag, source)?;
                let mut fused = rrf_fuse(results, semantic);
                fused.truncate(top_k.max(1));
                Ok(fused)
            }
            _ => {
                results.truncate(top_k.max(1));
                Ok(results)
            }
        }
    }

    /// 按 id 取回记忆：用 `id` 的 fast field 列定位 DocAddress，
    /// 只反序列化命中的那几条，避免 `export_all` 的全量扫描。
    pub fn fetch_by_ids(
        &self,
        ids: &std::collections::HashSet<u64>,
    ) -> anyhow::Result<Vec<Memory>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let searcher = self.reader.searcher();
        let mut results = Vec::with_capacity(ids.len());
        for (segment_ord, segment_reader) in searcher.segment_readers().iter().enumerate() {
            let id_column = segment_reader.fast_fields().u64(ID_FIELD_NAME)?;
            for doc_id in 0..segment_reader.max_doc() {
                let Some(id) = id_column.first(doc_id) else {
                    continue;
                };
                if !ids.contains(&id) {
                    continue;
                }
                let address = tantivy::DocAddress {
                    segment_ord: segment_ord as u32,
                    doc_id,
                };
                if let Ok(document) = searcher.doc::<TantivyDocument>(address) {
                    results.push(self.doc_to_memory(&document));
                }
            }
        }
        results.sort_by_key(|memory| memory.id);
        Ok(results)
    }

    /// 语义检索：余弦暴力召回 → 按 id 取回 Memory → tag/source 过滤。
    ///
    /// 向量层没有 tag/source 字段，过滤只能在取回后做，
    /// 因此候选数放大为 `top_k*10`（至少 100），过滤后截断 top_k。
    pub fn semantic_search(
        &self,
        q_vec: &[f32],
        top_k: usize,
        tag: Option<&str>,
        source: Option<&str>,
    ) -> anyhow::Result<Vec<Memory>> {
        let Some(vector_store) = self.vectors.as_ref() else {
            return Ok(Vec::new());
        };
        let candidate_limit = top_k.max(1).saturating_mul(10).max(100);
        let hits = vector_store.search_cosine(q_vec, candidate_limit)?;
        if hits.is_empty() {
            return Ok(Vec::new());
        }

        let wanted: std::collections::HashSet<u64> = hits.iter().map(|(id, _)| *id).collect();
        // 只取命中的那 100 条：走 id 的 fast field 定位，不做全量反序列化。
        let mut by_id: std::collections::HashMap<u64, Memory> = std::collections::HashMap::new();
        for memory in self.fetch_by_ids(&wanted)? {
            by_id.insert(memory.id, memory);
        }

        let mut results = Vec::with_capacity(hits.len());
        for (id, cosine) in hits {
            let Some(mut memory) = by_id.remove(&id) else {
                continue;
            };
            if tag.is_some_and(|tag| !memory.tags.contains(tag)) {
                continue;
            }
            if source.is_some_and(|source| !memory.source.contains(source)) {
                continue;
            }
            memory.score = Some(f64::from(cosine));
            results.push(memory);
        }
        results.truncate(top_k.max(1));
        Ok(results)
    }

    pub fn list(
        &self,
        limit: usize,
        offset: usize,
        source: Option<&str>,
    ) -> anyhow::Result<Vec<Memory>> {
        use tantivy::Order;
        use tantivy::collector::TopDocs;

        let searcher = self.reader.searcher();
        let query = if let Some(source) = source {
            let parser = QueryParser::for_index(&self.index, vec![self.fields.source]);
            Box::new(parser.parse_query(source)?) as Box<dyn tantivy::query::Query>
        } else {
            Box::new(AllQuery)
        };

        let top_docs = searcher.search(
            &query,
            &TopDocs::with_limit((offset + limit).max(1))
                .order_by_fast_field::<f64>("created_at", Order::Desc),
        )?;

        let mut results = Vec::new();
        for (_, address) in top_docs.iter().skip(offset).take(limit) {
            let document = searcher.doc::<TantivyDocument>(*address)?;
            results.push(self.doc_to_memory(&document));
        }
        Ok(results)
    }

    pub fn status(&self) -> SdsStatus {
        let index_dir = self.data_dir.join(INDEX_DIR);
        let memories = self.reader.searcher().num_docs();
        let segments = self.segment_ids().len();
        SdsStatus {
            memories,
            index_size: dir_size(&index_dir),
            index_path: index_dir.to_string_lossy().to_string(),
            segments,
            files: count_files(&index_dir),
            fragmentation_rate: if memories == 0 {
                0.0
            } else {
                (((segments.saturating_sub(1)) as f64 / memories as f64) * 100.0).min(100.0)
            },
            schema_version: self.schema_version,
            tmp_files: tmp_stats(&index_dir).0,
            tmp_size: tmp_stats(&index_dir).1,
        }
    }

    /// 导出所有活文档，按 id 正序。
    pub fn export_all(&self) -> anyhow::Result<Vec<Memory>> {
        let searcher = self.reader.searcher();
        let mut results = Vec::new();
        let mut seen_ids = std::collections::BTreeSet::new();

        for (segment_ord, segment_reader) in searcher.segment_readers().iter().enumerate() {
            for doc_id in 0..segment_reader.max_doc() {
                let address = tantivy::DocAddress {
                    segment_ord: segment_ord as u32,
                    doc_id,
                };
                let document = match searcher.doc::<TantivyDocument>(address) {
                    Ok(document) => document,
                    Err(_) => continue,
                };
                let id = self.get_u64(&document, self.fields.id);
                if id != 0 && seen_ids.insert(id) {
                    results.push(self.doc_to_memory(&document));
                }
            }
        }
        results.sort_by_key(|memory| memory.id);
        Ok(results)
    }

    pub fn all(&self) -> anyhow::Result<Vec<Memory>> {
        use tantivy::Order;
        use tantivy::collector::TopDocs;

        let searcher = self.reader.searcher();
        let limit = searcher.num_docs() as usize;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let top_docs = searcher.search(
            &AllQuery,
            &TopDocs::with_limit(limit).order_by_fast_field::<f64>("created_at", Order::Desc),
        )?;
        top_docs
            .into_iter()
            .map(|(_, address)| {
                let document = searcher.doc::<TantivyDocument>(address)?;
                Ok(self.doc_to_memory(&document))
            })
            .collect()
    }

    pub fn max_id(&self) -> anyhow::Result<u64> {
        let path = self.data_dir.join(COUNTER_FILE);
        if !path.exists() {
            return Ok(0);
        }
        let value = std::fs::read_to_string(path)?;
        Ok(value.trim().parse::<u64>().unwrap_or(0))
    }

    pub fn segment_ids(&self) -> Vec<SegmentId> {
        self.reader
            .searcher()
            .segment_readers()
            .iter()
            .map(|segment_reader| segment_reader.segment_id())
            .collect()
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn get_u64(&self, document: &TantivyDocument, field: Field) -> u64 {
        document
            .get_first(field)
            .map(|value| value.as_u64().unwrap_or(0))
            .unwrap_or(0)
    }

    fn get_str(&self, document: &TantivyDocument, field: Field) -> String {
        document
            .get_first(field)
            .map(|value| value.as_str().unwrap_or("").to_string())
            .unwrap_or_default()
    }

    fn get_f64(&self, document: &TantivyDocument, field: Field) -> f64 {
        document
            .get_first(field)
            .map(|value| value.as_f64().unwrap_or(0.0))
            .unwrap_or(0.0)
    }

    fn doc_to_memory(&self, document: &TantivyDocument) -> Memory {
        let id = self.get_u64(document, self.fields.id);
        let metadata = self.metadata.get_or_default(id);
        Memory {
            id,
            text: self.get_str(document, self.fields.text),
            source: self.get_str(document, self.fields.source),
            tags: self.get_str(document, self.fields.tags),
            created_at: self.get_f64(document, self.fields.created_at),
            score: None,
            memory_type: metadata.memory_type,
            importance: metadata.importance,
        }
    }

    fn build_memory_list(
        &self,
        top_docs: &[(f32, tantivy::DocAddress)],
    ) -> anyhow::Result<Vec<Memory>> {
        let searcher = self.reader.searcher();
        let mut results = Vec::with_capacity(top_docs.len());
        for (score, address) in top_docs {
            let document = searcher.doc::<TantivyDocument>(*address)?;
            let mut memory = self.doc_to_memory(&document);
            memory.score = Some(f64::from(*score));
            results.push(memory);
        }
        Ok(results)
    }

    fn rerank_memory_list(&self, results: &mut [Memory]) {
        if results.is_empty() {
            return;
        }
        let max_bm25 = results
            .iter()
            .filter_map(|memory| memory.score)
            .fold(0.0_f64, f64::max);
        let now = chrono::Utc::now().timestamp() as f64;
        for memory in results.iter_mut() {
            let bm25 = memory.score.unwrap_or(0.0);
            let bm25_norm = if max_bm25 > 0.0 { bm25 / max_bm25 } else { 0.0 };
            memory.score = Some(
                0.55 * bm25_norm
                    + 0.20 * recency_score(memory.created_at, now)
                    + 0.25 * importance_score(memory.importance),
            );
        }
        results.sort_by(|left, right| {
            right
                .score
                .unwrap_or(0.0)
                .total_cmp(&left.score.unwrap_or(0.0))
        });
    }

    /// 是否加载了向量旁车。
    pub fn has_vectors(&self) -> bool {
        self.vectors.is_some()
    }

    /// 向量旁车维度（无旁车时返回 None）。
    pub fn vector_dim(&self) -> Option<usize> {
        self.vectors.as_ref().map(|vs| vs.dim())
    }

    /// 向量旁车统计 (条数, 维度)；无旁车时返回 None。
    pub fn vector_stats(&self) -> Option<(usize, usize)> {
        self.vectors.as_ref().map(|vs| vs.stats())
    }
}

/// 统计索引目录里 `.tmp*` 文件的个数与总字节数。
fn tmp_stats(index_dir: &Path) -> (usize, u64) {
    let mut count = 0usize;
    let mut bytes = 0u64;
    let Ok(entries) = std::fs::read_dir(index_dir) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(".tmp") {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            count += 1;
            bytes += meta.len();
        }
    }
    (count, bytes)
}

/// 时间衰减分：按 180 天半衰指数衰减，越新越接近 1。
fn recency_score(created_at: f64, now: f64) -> f64 {
    let age_days = ((now - created_at) / 86_400.0).max(0.0);
    (-age_days / 180.0).exp()
}

/// 重要度归一分：importance/100，截断到 [0,1]。
fn importance_score(importance: f64) -> f64 {
    (importance / 100.0).clamp(0.0, 1.0)
}

/// RRF 融合：score = Σ 1/(k+rank)（rank 从 0 计），两路贡献累进；
/// 归一化后套 final = 0.70*rrf_norm + 0.10*recency + 0.20*importance，
/// 按融合分降序返回（不截断，由调用方决定 top_k）。
fn rrf_fuse(lexical: Vec<Memory>, semantic: Vec<Memory>) -> Vec<Memory> {
    let mut acc: std::collections::HashMap<u64, (Memory, f64)> = std::collections::HashMap::new();
    // 两路各自从 rank 0 编号：跨路连续编号会让后一路的排名被
    // 前一路的结果数整体压低，架空混合检索。
    for route in [lexical, semantic] {
        for (rank, mut memory) in route.into_iter().enumerate() {
            let contribution = 1.0 / (RRF_K + rank as f64);
            match acc.get_mut(&memory.id) {
                Some((_, score)) => *score += contribution,
                None => {
                    memory.score = None;
                    acc.insert(memory.id, (memory, contribution));
                }
            }
        }
    }

    let max_rrf = acc
        .values()
        .map(|(_, score)| *score)
        .fold(0.0_f64, f64::max);
    let now = chrono::Utc::now().timestamp() as f64;
    let mut fused: Vec<Memory> = acc
        .into_values()
        .map(|(mut memory, rrf)| {
            let rrf_norm = if max_rrf > 0.0 { rrf / max_rrf } else { 0.0 };
            memory.score = Some(
                0.70 * rrf_norm
                    + 0.10 * recency_score(memory.created_at, now)
                    + 0.20 * importance_score(memory.importance),
            );
            memory
        })
        .collect();
    fused.sort_by(|left, right| {
        right
            .score
            .unwrap_or(0.0)
            .total_cmp(&left.score.unwrap_or(0.0))
    });
    fused
}

impl SdsWriter {
    pub fn open(data_dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(data_dir.join(LOCK_FILE))?;
        lock_file
            .try_lock_exclusive()
            .map_err(|_| anyhow::anyhow!("无法获取写锁，可能有其他写入进程正在使用"))?;

        let schema_path = data_dir.join(SCHEMA_VERSION_FILE);
        if !schema_path.exists() {
            atomic_write(&schema_path, CURRENT_SCHEMA_VERSION.to_string().as_bytes())?;
        }

        let index = SdsIndex::open_readonly(data_dir)?;
        let writer = index.index.writer(WRITER_MEMORY_BUDGET)?;
        // CLI进程生命周期很短，后台合并来不及完成；统一由SDS显式管理段生命周期。
        writer.set_merge_policy(Box::new(NoMergePolicy));
        // 上次进程被强杀会留下 .tmp* 垃圾，启动时让 tantivy 回收一次（失败不阻断）。
        if let Err(err) = writer.garbage_collect_files().wait() {
            eprintln!("⚠️ 启动时垃圾回收失败（忽略）：{err}");
        }
        Ok(Self {
            index,
            writer,
            _lock_file: lock_file,
        })
    }

    pub fn store(&mut self, text: &str, source: &str, tags: &str) -> anyhow::Result<Memory> {
        self.store_with_options(text, source, tags, "fact", 50.0, false)
    }

    pub fn store_with_options(
        &mut self,
        text: &str,
        source: &str,
        tags: &str,
        memory_type: &str,
        importance: f64,
        dedupe: bool,
    ) -> anyhow::Result<Memory> {
        let hash = text_hash(text);
        let duplicate_id = if dedupe {
            self.index.metadata.find_hash(&hash)
        } else {
            None
        };
        if let Some(id) = duplicate_id {
            let existing = self.index.export_all()?.into_iter().find(|m| m.id == id);
            if let Some(existing) = existing {
                return Ok(existing);
            }
            self.index.metadata.remove(id);
        }
        let mut memory = self.write_doc(text, source, tags)?;
        memory.memory_type = memory_type.to_string();
        memory.importance = importance.clamp(0.0, 100.0);
        self.index.metadata.insert(
            memory.id,
            MemoryMeta {
                memory_type: memory.memory_type.clone(),
                importance: memory.importance,
                text_hash: hash,
                updated_at: chrono::Utc::now().timestamp() as f64,
            },
        );
        self.commit()?;
        Ok(memory)
    }

    pub fn replace(
        &mut self,
        id: u64,
        text: &str,
        source: &str,
        tags: &str,
        memory_type: &str,
        importance: f64,
    ) -> anyhow::Result<Memory> {
        let memory = self.replace_inner(id, text, source, tags, memory_type, importance)?;
        self.commit()?;
        Ok(memory)
    }

    /// 覆盖写入但不提交：`replace` 与批量 upsert 共用。
    fn replace_inner(
        &mut self,
        id: u64,
        text: &str,
        source: &str,
        tags: &str,
        memory_type: &str,
        importance: f64,
    ) -> anyhow::Result<Memory> {
        let term = tantivy::Term::from_field_u64(self.index.fields.id, id);
        let query = TermQuery::new(term, IndexRecordOption::Basic);
        if self
            .index
            .reader
            .searcher()
            .search(&query, &tantivy::collector::Count)?
            == 0
        {
            anyhow::bail!("未找到要upsert的记忆id={id}");
        }
        self.writer.delete_query(Box::new(query))?;
        let mut memory = self.write_doc_with_id(id, text, source, tags)?;
        memory.memory_type = memory_type.to_string();
        memory.importance = importance.clamp(0.0, 100.0);
        self.index.metadata.insert(
            id,
            MemoryMeta {
                memory_type: memory.memory_type.clone(),
                importance: memory.importance,
                text_hash: text_hash(text),
                updated_at: chrono::Utc::now().timestamp() as f64,
            },
        );
        // 文本已变，旧向量过期：移除旁车向量，待下次 sds embed 回填。
        self.sync_vector_removal(&[id])?;
        Ok(memory)
    }

    /// 批量写入，不自动提交；调用方完成批次后必须调用 commit。
    pub fn batch_store(&mut self, text: &str, source: &str, tags: &str) -> anyhow::Result<Memory> {
        let outcome =
            self.batch_store_with_options(text, source, tags, &BatchStoreOptions::default())?;
        Ok(match outcome {
            BatchOutcome::Inserted(memory)
            | BatchOutcome::Skipped(memory)
            | BatchOutcome::Replaced(memory) => memory,
        })
    }

    /// 批量写入一条（带选项，**不提交**）。
    ///
    /// 与 `store_with_options` 的唯一差别是不调用 `commit`：批量场景由调用方
    /// 每 N 条提交一次，避免每条一次 segment 提交。`dedupe` 只查 metadata 的
    /// 哈希索引（O(1)），不做 `export_all` 全量导出。
    pub fn batch_store_with_options(
        &mut self,
        text: &str,
        source: &str,
        tags: &str,
        opts: &BatchStoreOptions<'_>,
    ) -> anyhow::Result<BatchOutcome> {
        if text.trim().is_empty() {
            anyhow::bail!("text 不能为空");
        }
        if let Some(id) = opts.upsert_id {
            let ids: std::collections::HashSet<u64> = std::iter::once(id).collect();
            if self.fetch_by_ids(&ids)?.is_empty() {
                anyhow::bail!("未找到要 upsert 的记忆 id={id}");
            }
            let memory =
                self.replace_inner(id, text, source, tags, opts.memory_type, opts.importance)?;
            return Ok(BatchOutcome::Replaced(memory));
        }
        if opts.dedupe {
            let hash = text_hash(text);
            if let Some(id) = self.index.metadata.find_hash(&hash) {
                // 同文本已在 metadata 里：即使那条还没提交（取不回文档），也算跳过，
                // 不能退化成再写一条。
                let ids: std::collections::HashSet<u64> = std::iter::once(id).collect();
                let existing = self.fetch_by_ids(&ids)?.into_iter().next();
                let meta = self.index.metadata.get_or_default(id);
                let memory = existing.unwrap_or(Memory {
                    id,
                    text: text.to_string(),
                    source: source.to_string(),
                    tags: tags.to_string(),
                    created_at: meta.updated_at,
                    score: None,
                    memory_type: meta.memory_type.clone(),
                    importance: meta.importance,
                });
                return Ok(BatchOutcome::Skipped(memory));
            }
        }
        let mut memory = self.write_doc(text, source, tags)?;
        memory.memory_type = opts.memory_type.to_string();
        memory.importance = opts.importance.clamp(0.0, 100.0);
        self.index.metadata.insert(
            memory.id,
            MemoryMeta {
                memory_type: memory.memory_type.clone(),
                importance: memory.importance,
                text_hash: text_hash(text),
                updated_at: chrono::Utc::now().timestamp() as f64,
            },
        );
        Ok(BatchOutcome::Inserted(memory))
    }

    pub fn commit(&mut self) -> anyhow::Result<()> {
        self.flush()?;
        if self.segment_ids().len() > AUTO_COMPACT_SEGMENT_THRESHOLD {
            self.auto_compact_bounded()?;
        }
        Ok(())
    }

    /// 段数超过阈值时的**有界**归并：只合并文档数最少的一批段，最多两轮，
    /// 且永远保留最大的那一个段不动。
    ///
    /// 之前这里调的是 `merge_all_segments()`：在 236 MB / 14k 条的库上，
    /// 一次普通的 `sds store` 撞上段数阈值就会整库重写，实测 **23 秒**。
    /// 改成有界归并后同一场景只剩毫秒级的小段合并。
    fn auto_compact_bounded(&mut self) -> anyhow::Result<usize> {
        let mut operations = 0usize;
        while operations < AUTO_COMPACT_MAX_ROUNDS {
            let mut metas = self.index.index.searchable_segment_metas()?;
            if metas.len() <= AUTO_COMPACT_SEGMENT_THRESHOLD {
                break;
            }
            let before = metas.len();
            metas.sort_by_key(|meta| meta.num_docs());
            // 最大的那一段不参与合并，避免整库重写
            metas.pop();
            if metas.len() < 2 {
                break;
            }
            let take = metas.len().min(AUTO_COMPACT_MERGE_TAKE);
            let ids: Vec<SegmentId> = metas.iter().take(take).map(|meta| meta.id()).collect();
            if ids.len() < 2 {
                break;
            }
            self.writer.merge(&ids).wait()?;
            self.flush()?;
            operations += 1;
            if self.segment_ids().len() >= before {
                // 防御：这一轮没实际减少段数就别在原地打转
                break;
            }
        }
        Ok(operations)
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        self.writer.commit()?;
        self.index.reader.reload()?;
        self.index.metadata.persist()?;
        Ok(())
    }

    /// 同步维护向量旁车：移除指定 id 的向量，任一命中才落盘一次。
    /// 批量删除时传入全部 victim id，避免每条各 save 一次。
    fn sync_vector_removal(&mut self, ids: &[u64]) -> anyhow::Result<()> {
        let Some(vs) = self.index.vectors.as_mut() else {
            return Ok(());
        };
        let mut dirty = false;
        for &id in ids {
            if vs.has(id) {
                vs.remove(id);
                dirty = true;
            }
        }
        if dirty {
            vs.save(&self.index.data_dir)?;
        }
        Ok(())
    }

    pub fn delete(&mut self, id: u64) -> anyhow::Result<bool> {
        use tantivy::collector::Count;

        let term = tantivy::Term::from_field_u64(self.index.fields.id, id);
        let query = TermQuery::new(term, IndexRecordOption::Basic);
        if self.index.reader.searcher().search(&query, &Count)? == 0 {
            return Ok(false);
        }
        self.writer.delete_query(Box::new(query))?;
        self.index.metadata.remove(id);
        self.sync_vector_removal(&[id])?;
        self.commit()?;
        Ok(true)
    }

    pub fn delete_by_source(&mut self, source: &str) -> anyhow::Result<u64> {
        use tantivy::collector::Count;

        let parser = QueryParser::for_index(&self.index.index, vec![self.index.fields.source]);
        let query = parser.parse_query(source)?;
        let victims = self
            .index
            .export_all()?
            .into_iter()
            .filter(|memory| memory.source.contains(source))
            .map(|memory| memory.id)
            .collect::<Vec<_>>();
        let count = self.index.reader.searcher().search(&query, &Count)?;
        if count == 0 {
            return Ok(0);
        }
        self.writer.delete_query(query)?;
        for id in &victims {
            self.index.metadata.remove(*id);
        }
        // 批量删除：全部移除后统一 save 一次。
        self.sync_vector_removal(&victims)?;
        self.commit()?;
        Ok(count as u64)
    }

    /// 批量删除若干 id：单次按 id 建布尔查询、向量旁车统一 save 一次。
    /// 不自动提交——调用方在批末 commit。
    pub fn delete_ids(&mut self, ids: &[u64]) -> anyhow::Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut deleted = 0usize;
        // tantivy 布尔查询子句数有上限，分批构造查询。
        for chunk in ids.chunks(BOOL_QUERY_CHUNK) {
            let mut clauses: Vec<(Occur, Box<dyn tantivy::query::Query>)> =
                Vec::with_capacity(chunk.len());
            for id in chunk {
                let term = tantivy::Term::from_field_u64(self.index.fields.id, *id);
                clauses.push((
                    Occur::Should,
                    Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
                ));
            }
            self.writer
                .delete_query(Box::new(BooleanQuery::new(clauses)))?;
            for id in chunk {
                self.index.metadata.remove(*id);
            }
            deleted += chunk.len();
        }
        self.sync_vector_removal(ids)?;
        Ok(deleted)
    }

    /// 去重：同一 (source, tags) 只保留 id 最大（最新）的一条，删掉历史旧版。
    /// `source_filter` 给定时只处理 source 包含该子串的条目；`dry_run` 只统计不删。
    pub fn dedupe_keep_newest(
        &mut self,
        source_filter: Option<&str>,
        dry_run: bool,
    ) -> anyhow::Result<DedupeStats> {
        let mut groups: std::collections::HashMap<(String, String), Vec<u64>> =
            std::collections::HashMap::new();
        for memory in self.index.export_all()? {
            if let Some(filter) = source_filter
                && !memory.source.contains(filter)
            {
                continue;
            }
            groups
                .entry((memory.source, memory.tags))
                .or_default()
                .push(memory.id);
        }
        let keys = groups.len();
        let mut duplicate_keys = 0usize;
        let mut victims: Vec<u64> = Vec::new();
        for ids in groups.values_mut() {
            if ids.len() > 1 {
                duplicate_keys += 1;
                ids.sort_unstable();
                victims.extend_from_slice(&ids[..ids.len() - 1]);
            }
        }
        let stats = DedupeStats {
            keys,
            duplicate_keys,
            removed: if dry_run { 0 } else { victims.len() },
            pending_removal: victims.len(),
            dry_run,
        };
        if dry_run || victims.is_empty() {
            return Ok(stats);
        }
        self.delete_ids(&victims)?;
        self.commit()?;
        Ok(stats)
    }

    /// 将索引中所有可搜索段合并为一个段，并回收旧段文件。
    pub fn compact(&mut self) -> anyhow::Result<CompactStats> {
        let started_at = std::time::Instant::now();
        let index_dir = self.index.data_dir.join(INDEX_DIR);

        self.flush()?;

        let segments_before = self.segment_ids().len();
        let files_before = count_files(&index_dir);
        let size_before = dir_size_u64(&index_dir);
        let memories = self.reader.searcher().num_docs();

        let merge_operations = self.merge_all_segments()?;

        let segments_after = self.segment_ids().len();
        let files_after = count_files(&index_dir);
        let size_after = dir_size_u64(&index_dir);

        Ok(CompactStats {
            segments_before,
            segments_after,
            files_before,
            files_after,
            size_before: fmt_bytes(size_before),
            size_after: fmt_bytes(size_after),
            memories,
            merge_operations,
            elapsed_ms: started_at.elapsed().as_millis() as u64,
        })
    }

    /// 回收孤儿临时文件。
    ///
    /// 1. `garbage_collect_files()` 清 tantivy 登记过的文件（正常退出会清，被强杀会漏）；
    /// 2. 兜底扫 `tantivy_index/.tmp*`，只删修改时间早于 `min_age` 的，
    ///    避免误删正在写入的 writer 的临时文件。
    pub fn gc(&mut self, dry_run: bool, min_age: std::time::Duration) -> anyhow::Result<GcStats> {
        let index_dir = self.index.data_dir.join(INDEX_DIR);
        let mut gc_collected = 0usize;
        if !dry_run {
            match self.writer.garbage_collect_files().wait() {
                Ok(result) => gc_collected = result.deleted_files.len(),
                Err(err) => eprintln!("⚠️ tantivy 垃圾回收失败：{err}"),
            }
        }

        let now = std::time::SystemTime::now();
        let mut swept_files = 0usize;
        let mut swept_bytes = 0u64;
        for entry in std::fs::read_dir(&index_dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with(".tmp") {
                continue;
            }
            let meta = entry.metadata()?;
            if !meta.is_file() {
                continue;
            }
            let age = meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .unwrap_or_default();
            if age < min_age {
                continue;
            }
            swept_files += 1;
            swept_bytes += meta.len();
            if !dry_run {
                std::fs::remove_file(entry.path())?;
            }
        }

        let (remaining_tmp_files, remaining_tmp_bytes) = tmp_stats(&index_dir);
        Ok(GcStats {
            gc_collected,
            swept_files,
            swept_bytes,
            remaining_tmp_files,
            remaining_tmp_bytes,
            dry_run,
        })
    }

    fn merge_all_segments(&mut self) -> anyhow::Result<usize> {
        let mut merge_operations = 0;
        while self.segment_ids().len() > 1 {
            let ids = self.segment_ids();
            for batch in ids.chunks(COMPACT_MERGE_BATCH_SIZE) {
                if batch.len() > 1 {
                    self.writer.merge(batch).wait()?;
                    merge_operations += 1;
                }
            }
            // 每轮提交并刷新，下一轮基于最新段列表继续归并。
            self.flush()?;
        }
        Ok(merge_operations)
    }

    pub fn set_counter(&self, value: u64) -> anyhow::Result<()> {
        atomic_write(
            &self.index.data_dir.join(COUNTER_FILE),
            value.to_string().as_bytes(),
        )
    }

    fn next_id(&self) -> anyhow::Result<u64> {
        let id = self.index.max_id()?.saturating_add(1);
        self.set_counter(id)?;
        Ok(id)
    }

    fn write_doc(&mut self, text: &str, source: &str, tags: &str) -> anyhow::Result<Memory> {
        let id = self.next_id()?;
        self.write_doc_with_id(id, text, source, tags)
    }

    fn write_doc_with_id(
        &mut self,
        id: u64,
        text: &str,
        source: &str,
        tags: &str,
    ) -> anyhow::Result<Memory> {
        let created_at = chrono::Utc::now().timestamp() as f64;
        let mut document = TantivyDocument::default();
        document.add_u64(self.index.fields.id, id);
        document.add_text(self.index.fields.text, text);
        document.add_text(self.index.fields.text_lower, text.to_lowercase());
        document.add_text(self.index.fields.source, source);
        document.add_text(self.index.fields.tags, tags);
        document.add_f64(self.index.fields.created_at, created_at);
        self.writer.add_document(document)?;

        Ok(Memory {
            id,
            text: text.to_string(),
            source: source.to_string(),
            tags: tags.to_string(),
            created_at,
            score: None,
            memory_type: "legacy".to_string(),
            importance: 50.0,
        })
    }
}

impl Deref for SdsWriter {
    type Target = SdsIndex;

    fn deref(&self) -> &Self::Target {
        &self.index
    }
}

/// 临时文件回收统计。
#[derive(serde::Serialize, Debug)]
pub struct GcStats {
    /// tantivy 的 garbage_collect_files 删除的文件数
    pub gc_collected: usize,
    /// 兜底扫描删除的 .tmp* 文件数
    pub swept_files: usize,
    /// 兜底扫描删除的字节数
    pub swept_bytes: u64,
    /// 剩余 .tmp* 文件数
    pub remaining_tmp_files: usize,
    /// 剩余 .tmp* 字节数
    pub remaining_tmp_bytes: u64,
    pub dry_run: bool,
}

#[derive(serde::Serialize, Debug)]
pub struct SdsStatus {
    pub memories: u64,
    pub index_size: String,
    pub index_path: String,
    pub segments: usize,
    pub files: usize,
    pub fragmentation_rate: f64,
    pub schema_version: u32,
    /// 索引目录里残留的 .tmp* 文件数（被强杀的 writer 留下的垃圾）
    pub tmp_files: usize,
    /// 上述文件占用的字节数
    pub tmp_size: u64,
}

#[derive(serde::Serialize, Debug)]
pub struct DedupeStats {
    /// 参与分组的 (source, tags) 键数
    pub keys: usize,
    /// 存在多条副本的键数
    pub duplicate_keys: usize,
    /// 实际删除的旧条目数（dry_run 时为 0）
    pub removed: usize,
    /// 本次可删的旧条目数（dry_run 时用于预览）
    pub pending_removal: usize,
    pub dry_run: bool,
}

#[derive(serde::Serialize, Debug)]
pub struct CompactStats {
    pub segments_before: usize,
    pub segments_after: usize,
    pub files_before: usize,
    pub files_after: usize,
    pub size_before: String,
    pub size_after: String,
    pub memories: u64,
    pub merge_operations: usize,
    pub elapsed_ms: u64,
}

fn fmt_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn count_files(path: &Path) -> usize {
    let mut count = 0;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                count += count_files(&path);
            } else {
                count += 1;
            }
        }
    }
    count
}

fn dir_size(path: &Path) -> String {
    fmt_bytes(dir_size_u64(path))
}

fn dir_size_u64(path: &Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                total += dir_size_u64(&path);
            } else {
                total += entry.metadata().map(|metadata| metadata.len()).unwrap_or(0);
            }
        }
    }
    total
}
