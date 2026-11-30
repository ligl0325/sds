#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""SDS 极限压测脚本（可复现）。

用法：
    python3 scripts/stress.py --bin ./target/release/sds --docs 20000 --out docs/stress-report.md

覆盖：大数据量入库、单条写跨段阈值、并发检索、写锁竞争、超长文本/查询、
退化输入、孤儿临时文件回收。只用标准库，不依赖网络与 embedding 服务。

所有数据写在 --home 指定的临时 HOME 下（默认 /tmp/sds_stress_home），不会碰 ~/.sds。
"""

import argparse
import json
import os
import platform
import random
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor

WORDS = [
    "北道私埠", "候石船", "角票断齿", "旧钉坊", "扁座刻线", "田氏钉账",
    "钟山", "封物登记", "守水人", "坛字碑", "铜楔", "缝底门", "北渎水眼",
    "镇抚司", "旗尉", "破罡刀", "锁气诏", "缚灵索", "认气牌",
    "青灰宗", "血墨门", "矿场货", "旧物铺", "周秉", "黄贵", "沈犁", "裴野",
    "料场", "签号", "描线", "钉座", "背料人", "车马店", "旱路", "旧窑",
]


def now_ms():
    return time.perf_counter() * 1000.0


def pct(values, q):
    if not values:
        return 0.0
    s = sorted(values)
    idx = min(len(s) - 1, max(0, int(round((len(s) - 1) * q))))
    return s[idx]


class Runner:
    def __init__(self, bin_path, home):
        self.bin = bin_path
        self.home = home
        self.env = {**os.environ, "HOME": home}

    def run(self, args, stdin_data=None, timeout=600):
        t0 = now_ms()
        proc = subprocess.run(
            [self.bin] + args,
            input=stdin_data,
            capture_output=True,
            text=True,
            env=self.env,
            timeout=timeout,
        )
        return now_ms() - t0, proc

    def json(self, args, stdin_data=None):
        dt, proc = self.run(args, stdin_data)
        if proc.returncode != 0:
            raise RuntimeError("命令失败 %s: %s" % (args, proc.stderr[:400]))
        return dt, json.loads(proc.stdout)

    def timed_rss(self, args, stdin_data=None):
        """用 GNU time 取峰值 RSS（KB）。"""
        rss_file = os.path.join(self.home, ".rss")
        cmd = ["/usr/bin/time", "-f", "%M", "-o", rss_file, self.bin] + args
        t0 = now_ms()
        proc = subprocess.run(
            cmd, input=stdin_data, capture_output=True, text=True, env=self.env, timeout=900
        )
        dt = now_ms() - t0
        rss = 0
        try:
            rss = int(open(rss_file).read().strip().splitlines()[-1])
        except (OSError, ValueError, IndexError):
            pass
        if proc.returncode != 0:
            raise RuntimeError("命令失败 %s: %s" % (args, proc.stderr[:400]))
        return dt, rss


def make_docs(n, seed=42):
    rnd = random.Random(seed)
    for i in range(n):
        w = " ".join(rnd.choice(WORDS) for _ in range(rnd.randint(6, 14)))
        yield json.dumps(
            {
                "text": "压测文档#%06d：%s。编号%06d 用于核对。" % (i, w, i),
                "source": "stress",
                "tags": "stress,压测",
            },
            ensure_ascii=False,
        )


def mb(nbytes):
    return nbytes / 1048576.0


def host_info():
    cpu = platform.processor() or "unknown"
    try:
        with open("/proc/cpuinfo") as f:
            for line in f:
                if line.startswith("model name"):
                    cpu = line.split(":", 1)[1].strip()
                    break
    except OSError:
        pass
    mem_kb = 0
    try:
        with open("/proc/meminfo") as f:
            for line in f:
                if line.startswith("MemTotal"):
                    mem_kb = int(line.split()[1])
                    break
    except OSError:
        pass
    try:
        load = os.getloadavg()
    except OSError:
        load = (0.0, 0.0, 0.0)
    return cpu, mem_kb / 1048576.0, load


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", default="./target/release/sds")
    ap.add_argument("--docs", type=int, default=20000)
    ap.add_argument("--home", default="/tmp/sds_stress_home")
    ap.add_argument("--out", default="")
    ap.add_argument("--keep", action="store_true", help="保留压测数据目录")
    args = ap.parse_args()

    if not os.path.isfile(args.bin):
        sys.exit("找不到可执行文件：%s（先 cargo build --release）" % args.bin)

    shutil.rmtree(args.home, ignore_errors=True)
    os.makedirs(args.home, exist_ok=True)
    r = Runner(os.path.abspath(args.bin), args.home)
    rows = []
    notes = []

    def add(name, detail, value):
        rows.append((name, detail, value))

    cpu, mem_gb, load = host_info()
    print("机器：%s / %.1f GB / load %.2f" % (cpu, mem_gb, load[0]))

    # ── 0. 空库基线 ──
    dt, st = r.json(["status", "--json"])
    add("空库 status", "冷启动", "%.0f ms" % dt)
    assert st["memories"] == 0

    # ── 1. 大数据量入库 ──
    payload = "\n".join(make_docs(args.docs)) + "\n"
    payload_mb = mb(len(payload.encode("utf-8")))
    dt, rss = r.timed_rss(
        ["store-batch", "--file", "-", "--commit-every", "500"], stdin_data=payload
    )
    add("批量入库", "%d 条 / %.1f MB JSONL" % (args.docs, payload_mb),
        "%.2f s（%.0f 条/秒，峰值 RSS %.0f MB）" % (dt / 1000.0, args.docs / (dt / 1000.0), rss / 1024.0))
    dt, st = r.json(["status", "--json"])
    add("入库后 status", "memories / segments / 索引", "%d 条 / %d 段 / %s" % (st["memories"], st["segments"], st["index_size"]))
    assert st["memories"] == args.docs, (st["memories"], args.docs)

    # ── 2. 检索延迟 ──
    queries = [" ".join(random.Random(i).sample(WORDS, 3)) for i in range(30)]
    lat = []
    for q in queries:
        dt, rows_json = r.json(["search", q, "--mode", "lexical", "--json", "--top", "10"])
        lat.append(dt)
        assert isinstance(rows_json, list)
    dt, hits = r.json(["search", "北道私埠 角票", "--mode", "lexical", "--json", "--top", "100"])
    add("词法检索", "30 次不同查询（top=10）",
        "p50 %.0f ms / p95 %.0f ms / max %.0f ms" % (pct(lat, 0.5), pct(lat, 0.95), max(lat)))
    add("检索 top=100", "热门词一次", "%.0f ms，命中 %d 条" % (dt, len(hits)))

    # ── 3. 单条写：跨过段阈值（验证不再整库重写）──
    seg_before = st["segments"]
    singles = []
    singles_n = 60
    for i in range(singles_n):
        dt, proc = r.run(["store", "压测单条#%03d 北道私埠 角票" % i, "--source", "stress-single"])
        if proc.returncode != 0:
            raise RuntimeError(proc.stderr[:300])
        singles.append(dt)
    _, st2 = r.json(["status", "--json"])
    add("单条 store × 60", "从 %d 段起步，跨阈值" % seg_before,
        "p50 %.0f ms / p95 %.0f ms / **max %.0f ms**，段数 %d→%d"
        % (pct(singles, 0.5), pct(singles, 0.95), max(singles), seg_before, st2["segments"]))
    notes.append("单条 store 的最坏耗时必须远小于整库重写（历史上是 23 s 级）。")

    # ── 4. 并发检索 ──
    def one_search(i):
        dt, proc = r.run(["search", "北道私埠 旧钉坊", "--mode", "lexical", "--json", "--top", "5"])
        return proc.returncode, dt

    t0 = now_ms()
    with ThreadPoolExecutor(max_workers=8) as pool:
        outs = list(pool.map(one_search, range(24)))
    wall = now_ms() - t0
    fails = [o for o in outs if o[0] != 0]
    assert not fails, fails
    add("并发检索", "8 并发 × 24 次（含进程启动）",
        "墙钟 %.2f s，全部成功，单次中位 %.0f ms" % (wall / 1000.0, statistics.median([o[1] for o in outs])))

    # ── 5. 写锁竞争 ──
    before = st2["memories"]
    lock_fail = 0
    ok = 0
    for i in range(10):
        with ThreadPoolExecutor(max_workers=2) as pool:
            f1 = pool.submit(r.run, ["store", "写锁竞争 A%d" % i, "--source", "lock"])
            f2 = pool.submit(r.run, ["store", "写锁竞争 B%d" % i, "--source", "lock"])
            for fut in (f1, f2):
                _, proc = fut.result()
                if proc.returncode == 0:
                    ok += 1
                else:
                    lock_fail += 1
                    assert "写锁" in proc.stderr or "lock" in proc.stderr.lower(), proc.stderr[:200]
    _, st3 = r.json(["status", "--json"])
    add("写锁竞争", "10 轮双进程同时写", "成功 %d / 被锁拒绝 %d；memories %d→%d（无脏写）"
        % (ok, lock_fail, before, st3["memories"]))
    assert st3["memories"] == before + ok, (st3["memories"], before, ok)

    # ── 6. 超长文本（1 MB 单条）──
    big = "岭" * 1_000_000
    line = json.dumps({"text": big, "source": "stress-big"}, ensure_ascii=False) + "\n"
    dt, proc = r.run(["store-batch", "--file", "-"], stdin_data=line)
    if proc.returncode != 0:
        raise RuntimeError(proc.stderr[:300])
    add("超长文本入库", "单条 1 MB（1e6 汉字）", "%.2f s" % (dt / 1000.0))

    # ── 7. 超长查询 + 退化输入 ──
    long_q = "北道私埠" * 2000  # 8000 字
    dt, proc = r.run(["search", long_q, "--mode", "lexical", "--json"])
    add("超长查询", "8000 字查询词", "%.0f ms，退出码 %d" % (dt, proc.returncode))
    assert proc.returncode == 0

    # 空查询属于**按设计拒绝**；其余退化输入必须正常返回，不许 panic。
    cases = [
        ("空查询", "", False),
        ("纯标点", "，。！？……", True),
        ("emoji", "🧱⚒️🧭", True),
        ("单字", "的", True),
        ("超长英文", "x" * 4000, True),
    ]
    for label, q, should_succeed in cases:
        dt, proc = r.run(["search", q, "--mode", "lexical", "--json"])
        if should_succeed:
            assert proc.returncode == 0, (label, proc.stderr[:200])
            note = "%.0f ms，rc=0" % dt
        else:
            assert proc.returncode != 0, (label, "空查询本应按设计拒绝")
            assert "查询不能为空" in proc.stderr, (label, proc.stderr[:200])
            note = "%.0f ms，按设计拒绝（查询不能为空）" % dt
        add("退化输入 · " + label, "不许 panic", note)

    # ── 8. 孤儿临时文件回收 ──
    index_dir = os.path.join(args.home, ".sds", "tantivy_index")
    junk = 0
    old = time.time() - 3600  # gc 只回收 10 分钟以上的孤儿，这里把时间调旧
    for i in range(200):
        p = os.path.join(index_dir, ".tmpSTRESS%05d" % i)
        with open(p, "wb") as f:
            f.write(b"x" * 1024)
        os.utime(p, (old, old))
        junk += 1
    dt, gc = r.json(["gc", "--json"])
    add("孤儿临时文件回收", "手造 %d 个 .tmp*" % junk,
        "%.2f s，扫除 %d 个 / 剩余 %d" % (dt / 1000.0, gc["swept_files"], gc["remaining_tmp_files"]))
    assert gc["remaining_tmp_files"] == 0
    assert gc["swept_files"] >= junk

    # ── 9. 收尾状态 ──
    _, final = r.json(["status", "--json"])
    add("最终状态", "库规模", "%d 条 / %d 段 / %s / tmp=%d"
        % (final["memories"], final["segments"], final["index_size"], final["tmp_files"]))
    assert final["tmp_files"] == 0
    assert final["memories"] == args.docs + singles_n + ok + 1, (
        final["memories"], args.docs + singles_n + ok + 1)

    # ── 输出 markdown ──
    lines = []
    lines.append("## 压测环境\n")
    lines.append("- CPU: %s" % cpu)
    lines.append("- 内存: %.1f GB，压测前 load %.2f" % (mem_gb, load[0]))
    lines.append("- 二进制: `%s`" % os.path.abspath(args.bin))
    lines.append("- 规模: %d 条文档 + 1 条 1 MB 文档 + 并发/锁/退化输入" % args.docs)
    lines.append("")
    lines.append("## 结果\n")
    lines.append("| 场景 | 规模 | 结果 |")
    lines.append("|---|---|---|")
    for name, detail, value in rows:
        lines.append("| %s | %s | %s |" % (name, detail, value))
    lines.append("")
    if notes:
        lines.append("## 判定要点\n")
        for n in notes:
            lines.append("- " + n)
        lines.append("")
    text = "\n".join(lines)
    print("\n" + text)
    if args.out:
        with open(args.out, "w", encoding="utf-8") as f:
            f.write("# SDS 极限压测报告\n\n> 生成方式：`python3 scripts/stress.py`\n\n" + text + "\n")
        print("已写入 %s" % args.out)

    if not args.keep:
        shutil.rmtree(args.home, ignore_errors=True)


if __name__ == "__main__":
    main()
