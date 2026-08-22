//! Task 4：混合检索 + RRF 融合集成测试。
//!
//! 通过直接构造并落盘 VectorStore（mock 向量）注入固定语义，
//! 绕过网络 embedding，验证：
//! 1. 词法 0 命中时混合搜索靠语义命中（验收红线）
//! 2. 词法强信号在 RRF 下不被语义淹没
//! 3. 无 vectors.bin 时行为与旧版词法完全一致（回归保护）
//! 4. 调用方传 None 查询向量时走纯词法降级路径
//! 5. tag 过滤在混合模式下生效

use sds::index::{Memory, SdsIndex, SdsWriter};
use sds::vector_store::VectorStore;
use tempfile::TempDir;

const DIM: usize = 4;

/// 往 data_dir 写入 mock 向量旁车文件。
fn seed_vectors(dir: &TempDir, pairs: &[(u64, [f32; DIM])]) {
    let mut vs = VectorStore::new(DIM);
    for (id, vec) in pairs {
        vs.upsert(*id, vec).unwrap();
    }
    vs.save(dir.path()).unwrap();
}

/// 建一个含两条记忆的临时索引，返回 (dir, id_a, id_b)。
/// A 含“几点睡觉 作息时间”，B 为无关工作文本。
fn setup_two_records() -> (TempDir, u64, u64) {
    let dir = TempDir::new().unwrap();
    let (id_a, id_b) = {
        let mut writer = SdsWriter::open(dir.path()).unwrap();
        let a = writer.store("几点睡觉 作息时间", "cli", "作息").unwrap();
        let b = writer.store("项目会议纪要归档", "cli", "工作").unwrap();
        (a.id, b.id)
    };
    (dir, id_a, id_b)
}

/// 验收红线：词法搜不到的文本，混合搜索必须靠向量命中第 1。
#[test]
fn hybrid_finds_lexically_invisible_record() {
    let (dir, id_a, id_b) = setup_two_records();
    // 查询向量与 A 完全同向；B 正交
    seed_vectors(
        &dir,
        &[(id_a, [1.0, 0.0, 0.0, 0.0]), (id_b, [0.0, 1.0, 0.0, 0.0])],
    );
    let index = SdsIndex::open_readonly(dir.path()).unwrap();

    // 词法：查询词与 A 的分词无交集 → 0 条
    let lexical = index.search("就寝规律建议", 10, None, None).unwrap();
    assert!(
        !lexical.iter().any(|m| m.id == id_a),
        "词法不应命中 A（否则测试前提不成立）: {lexical:?}"
    );

    // 混合：A 应排第 1
    let q = [1.0f32, 0.0, 0.0, 0.0];
    let hybrid = index
        .search_with_vector("就寝规律建议", 10, None, None, Some(&q))
        .unwrap();
    assert!(!hybrid.is_empty());
    assert_eq!(
        hybrid[0].id,
        id_a,
        "语义最近的 A 应排第 1，实际: {:?}",
        hybrid.iter().map(|m| (m.id, m.score)).collect::<Vec<_>>()
    );
}

/// 词法精确命中的记录在 RRF 融合下仍应排第 1，
/// 即使另一条在语义上更近。
#[test]
fn lexical_strong_signal_survives_reranking() {
    let dir = TempDir::new().unwrap();
    let (id_zhang, id_other) = {
        let mut writer = SdsWriter::open(dir.path()).unwrap();
        let z = writer
            .store("张佳怡负责支付网关重构", "cli", "工作")
            .unwrap();
        let o = writer.store("团队周报复盘总结", "cli", "工作").unwrap();
        (z.id, o.id)
    };
    // 让“另一条”在语义上更接近查询向量
    seed_vectors(
        &dir,
        &[
            (id_zhang, [0.2, 0.98, 0.0, 0.0]),
            (id_other, [1.0, 0.0, 0.0, 0.0]),
        ],
    );
    let index = SdsIndex::open_readonly(dir.path()).unwrap();

    let q = [1.0f32, 0.0, 0.0, 0.0];
    let results = index
        .search_with_vector("张佳怡", 10, None, None, Some(&q))
        .unwrap();
    assert!(!results.is_empty());
    assert_eq!(
        results[0].id,
        id_zhang,
        "词法第 1 在融合后仍应是第 1，实际: {:?}",
        results.iter().map(|m| (m.id, m.score)).collect::<Vec<_>>()
    );
}

/// 词法有命中时，语义最近的记录仍应能登顶。
///
/// 暴露 rrf_fuse 跨路连续编号的 bug：修复前两路共享 enumerate，
/// 语义路的 rank 从词法结果数起算，导致纯语义命中被系统性压制——
/// 本例中 A 只靠语义召回（rank 被错编为 1），词法命中 B 排第 1。
#[test]
fn semantic_nearest_can_top_when_lexical_has_hits() {
    let dir = TempDir::new().unwrap();
    // B 先写入：词法搜“项目会议”命中它；不给它向量（尚未回填）。
    // A 后写入且重要度略高（+2 → 融合分 +0.004），
    // 用于修复后在两路 RRF 并列时确定性地打破平局；
    // 该差距（0.004）远小于 bug 造成的分差（约 0.0075），不影响 RED。
    let (id_b, id_a) = {
        let mut writer = SdsWriter::open(dir.path()).unwrap();
        let b = writer.store("项目会议纪要归档", "cli", "工作").unwrap();
        let a = writer
            .store_with_options("几点睡觉 作息时间", "cli", "作息", "fact", 52.0, false)
            .unwrap();
        (b.id, a.id)
    };
    // 只有 A 有向量，且与查询向量完全同向
    seed_vectors(&dir, &[(id_a, [1.0, 0.0, 0.0, 0.0])]);
    let index = SdsIndex::open_readonly(dir.path()).unwrap();

    // 前提校验：词法命中 B、不命中 A；语义最近的是 A。
    let lexical = index.search("项目会议", 10, None, None).unwrap();
    assert!(
        lexical.iter().any(|m| m.id == id_b),
        "词法应命中 B（否则测试前提不成立）: {lexical:?}"
    );
    assert!(
        !lexical.iter().any(|m| m.id == id_a),
        "词法不应命中 A（否则测试前提不成立）: {lexical:?}"
    );

    let q = [1.0f32, 0.0, 0.0, 0.0];
    let hybrid = index
        .search_with_vector("项目会议", 10, None, None, Some(&q))
        .unwrap();
    assert_eq!(
        hybrid.first().map(|m| m.id),
        Some(id_a),
        "词法非空时语义最近的 A 应排第 1，实际: {:?}",
        hybrid.iter().map(|m| (m.id, m.score)).collect::<Vec<_>>()
    );
}

/// 回归保护：无 vectors.bin 时，带不带查询向量结果都与旧版词法一致。
#[test]
fn without_vector_store_behaves_like_pure_lexical() {
    let (dir, _id_a, _id_b) = setup_two_records();
    let index = SdsIndex::open_readonly(dir.path()).unwrap();

    let baseline = index.search("作息", 10, None, None).unwrap();
    assert!(!baseline.is_empty(), "词法基线应有结果");

    let with_none = index
        .search_with_vector("作息", 10, None, None, None)
        .unwrap();
    let with_some = index
        .search_with_vector("作息", 10, None, None, Some(&[1.0, 0.0, 0.0, 0.0]))
        .unwrap();

    let same_ids = |list: &[Memory]| -> Vec<u64> { list.iter().map(|m| m.id).collect() };
    assert_eq!(same_ids(&baseline), same_ids(&with_none));
    assert_eq!(same_ids(&baseline), same_ids(&with_some));
    // 分数也应逐条一致（未触发融合）
    for (a, b) in baseline.iter().zip(with_some.iter()) {
        assert_eq!(a.score, b.score, "无向量文件时分数不应变化");
    }
}

/// 降级路径：有 vectors.bin 但调用方传 None 查询向量 → 纯词法，不融合。
#[test]
fn none_query_vector_degrades_to_lexical_even_with_vectors() {
    let (dir, id_a, id_b) = setup_two_records();
    seed_vectors(
        &dir,
        &[(id_a, [1.0, 0.0, 0.0, 0.0]), (id_b, [0.0, 1.0, 0.0, 0.0])],
    );
    let index = SdsIndex::open_readonly(dir.path()).unwrap();

    let degraded = index
        .search_with_vector("项目会议纪要", 10, None, None, None)
        .unwrap();
    let plain = index.search("项目会议纪要", 10, None, None).unwrap();
    let ids_of = |list: &[Memory]| -> Vec<u64> { list.iter().map(|m| m.id).collect() };
    assert_eq!(
        ids_of(&degraded),
        ids_of(&plain),
        "None 向量必须走纯词法路径"
    );
    assert!(ids_of(&degraded).contains(&id_b), "词法应正常命中 B");
}

/// 混合模式下 tag/source 过滤生效：语义更近但标签不符的记录被排除。
#[test]
fn tag_filter_applies_to_hybrid_results() {
    let dir = TempDir::new().unwrap();
    let (id_sleep, id_morning) = {
        let mut writer = SdsWriter::open(dir.path()).unwrap();
        let s = writer
            .store("几点睡觉 作息时间安排", "cli", "作息")
            .unwrap();
        let m = writer.store("晨间日程规划要点", "cli", "工作").unwrap();
        (s.id, m.id)
    };
    // 让“晨间”（tag=工作）语义上比“睡觉”更近
    seed_vectors(
        &dir,
        &[
            (id_sleep, [0.3, 0.95, 0.0, 0.0]),
            (id_morning, [1.0, 0.0, 0.0, 0.0]),
        ],
    );
    let index = SdsIndex::open_readonly(dir.path()).unwrap();

    let q = [1.0f32, 0.0, 0.0, 0.0];
    let results = index
        .search_with_vector("睡眠健康建议", 10, Some("作息"), None, Some(&q))
        .unwrap();
    assert!(
        results.iter().all(|m| m.tags.contains("作息")),
        "tag 过滤后不应混入其他标签: {results:?}"
    );
    assert!(
        !results.iter().any(|m| m.id == id_morning),
        "语义最近但 tag=工作 的记录应被过滤"
    );
    assert!(
        results.iter().any(|m| m.id == id_sleep),
        "tag 匹配的语义候选应保留"
    );
}

/// 删除记忆时同步移除向量旁车，避免“幽灵”语义命中。
#[test]
fn delete_removes_vector_sidecar_entry() {
    let (dir, id_a, id_b) = setup_two_records();
    seed_vectors(
        &dir,
        &[(id_a, [1.0, 0.0, 0.0, 0.0]), (id_b, [0.0, 1.0, 0.0, 0.0])],
    );

    {
        let mut writer = SdsWriter::open(dir.path()).unwrap();
        assert!(writer.delete(id_a).unwrap());
    }

    // 旁车文件必须真正移除该向量（不只是取回层跳过）。
    let vs = VectorStore::open(dir.path()).unwrap().expect("旁车应存在");
    assert!(!vs.has(id_a), "删除后向量旁车不得残留 id={id_a}");
    assert!(vs.has(id_b), "未删除的 id_b 向量应保留");

    let index = SdsIndex::open_readonly(dir.path()).unwrap();
    let q = [1.0f32, 0.0, 0.0, 0.0];
    let results = index
        .search_with_vector("随便什么查询", 10, None, None, Some(&q))
        .unwrap();
    assert!(
        !results.iter().any(|m| m.id == id_a),
        "已删除记录不得再通过向量召回"
    );
}

/// 按 source 批量删除同样同步移除向量，且只落盘不报错。
#[test]
fn delete_by_source_removes_vector_sidecar_entries() {
    let dir = TempDir::new().unwrap();
    let (id_keep, id_v1, id_v2) = {
        let mut writer = SdsWriter::open(dir.path()).unwrap();
        let k = writer.store("保留的日常记录", "cli", "日常").unwrap();
        let v1 = writer
            .store("小说第一章", "novel/星火燎原", "小说")
            .unwrap();
        let v2 = writer
            .store("小说第二章", "novel/星火燎原", "小说")
            .unwrap();
        (k.id, v1.id, v2.id)
    };
    seed_vectors(
        &dir,
        &[
            (id_keep, [1.0, 0.0, 0.0, 0.0]),
            (id_v1, [0.0, 1.0, 0.0, 0.0]),
            (id_v2, [0.0, 0.0, 1.0, 0.0]),
        ],
    );

    {
        let mut writer = SdsWriter::open(dir.path()).unwrap();
        let removed = writer.delete_by_source("novel/星火燎原").unwrap();
        assert_eq!(removed, 2);
    }

    let vs = VectorStore::open(dir.path()).unwrap().expect("旁车应存在");
    assert!(
        !vs.has(id_v1) && !vs.has(id_v2),
        "批量删除后两个向量都应移除"
    );
    assert!(vs.has(id_keep), "其他 source 的向量应保留");
}

/// replace（upsert）改写文本后，旧向量过期被移除，待下次 embed 回填。
#[test]
fn replace_stales_old_vector() {
    let dir = TempDir::new().unwrap();
    let id = {
        let mut writer = SdsWriter::open(dir.path()).unwrap();
        let m = writer.store("原始文本内容", "cli", "日常").unwrap();
        seed_vectors(&dir, &[(m.id, [1.0, 0.0, 0.0, 0.0])]);
        m.id
    };
    {
        let mut writer = SdsWriter::open(dir.path()).unwrap();
        writer
            .replace(id, "完全不同的新文本", "cli", "日常", "fact", 50.0)
            .unwrap();
    }

    let vs = VectorStore::open(dir.path()).unwrap().expect("旁车应存在");
    assert!(!vs.has(id), "文本改写后旧向量应过期移除");

    // 检索不受残留旧向量影响（新文本词法可正常命中）。
    let index = SdsIndex::open_readonly(dir.path()).unwrap();
    let results = index
        .search_with_vector("新文本", 10, None, None, Some(&[1.0, 0.0, 0.0, 0.0]))
        .unwrap();
    assert!(
        results.iter().any(|m| m.id == id),
        "改写后的记录仍应可通过检索命中"
    );
}
