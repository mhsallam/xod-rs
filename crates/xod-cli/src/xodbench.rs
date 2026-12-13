use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use xod_core::{
    CascadeRule, ColumnSpec, ColumnType, DurabilityMode, Encoding, PagedEngine, PagedOptions,
    PagedRow, TableSpec,
};
use xod_fs::FsStorage;

const WORDS: &[&str] = &[
    "lorem", "ipsum", "dolor", "sit", "amet", "consectetur", "adipiscing", "elit", "sed", "do",
    "eiusmod", "tempor", "incididunt", "ut", "labore", "et", "dolore", "magna", "aliqua", "enim",
    "minim", "veniam", "quis", "nostrud", "exercitation", "ullamco", "laboris", "nisi", "aliquip",
    "ex", "ea", "commodo", "consequat", "duis", "aute", "irure", "reprehenderit", "voluptate",
    "velit", "esse", "cillum", "fugiat", "nulla", "pariatur", "excepteur", "sint", "occaecat",
    "cupidatat", "non", "proident", "warehouse", "invoice", "shipment", "riyadh", "jeddah",
    "dammam", "order", "customer", "supplier", "ledger",
];

const COUNTRIES: &[&str] = &[
    "SA", "AE", "EG", "JO", "KW", "QA", "BH", "OM", "MA", "TN", "US", "GB", "DE", "FR", "IN",
    "PK", "TR", "MY", "ID", "NG",
];

const PAYLOAD_POOL_SIZE: usize = 4096;
const CATEGORIES: usize = 200;
const STATUSES: usize = 50;
const PAGE_SIZE_BYTES: usize = 524_288; // 512 KB, matched to XodBench .NET default

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(non_snake_case)]
pub struct RunStamp {
    pub Tool: String,
    pub LibraryVersion: String,
    pub GitCommit: String,
    pub GitWorkingTree: String,
    pub DotnetRuntime: String,
    pub CapturedAtUtc: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(non_snake_case)]
pub struct RunResult {
    pub Engine: String,
    pub EngineLabel: String,
    pub Suite: String,
    pub Scale: String,
    pub Iteration: usize,
    pub Metrics: BTreeMap<String, f64>,
    pub Stamp: RunStamp,
    pub Error: Option<String>,
}

/// Deterministic xorshift64* PRNG (fast, reproducible across runs).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn next_usize(&mut self, max_excl: usize) -> usize {
        (self.next_u64() as usize) % max_excl
    }
    fn next_range(&mut self, min_incl: usize, max_excl: usize) -> usize {
        min_incl + self.next_usize(max_excl - min_incl)
    }
    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
    }
}

fn distinct_random(rng: &mut Rng, count: usize, min_incl: usize, max_excl: usize) -> Vec<i64> {
    let mut set = HashSet::with_capacity(count);
    let mut out = Vec::with_capacity(count);
    while out.len() < count {
        let v = rng.next_range(min_incl, max_excl) as i64;
        if set.insert(v) {
            out.push(v);
        }
    }
    out
}

fn payload_pool() -> Vec<String> {
    let mut rng = Rng::new(1234);
    let mut pool = Vec::with_capacity(PAYLOAD_POOL_SIZE);
    let mut s = String::with_capacity(2600);
    for _ in 0..PAYLOAD_POOL_SIZE {
        s.clear();
        let target = 2300 + rng.next_usize(200);
        while s.len() < target {
            s.push_str(WORDS[rng.next_usize(WORDS.len())]);
            if rng.next_usize(12) == 0 {
                s.push_str(". ");
            } else {
                s.push(' ');
            }
        }
        s.truncate(target);
        pool.push(s.clone());
    }
    pool
}

fn dir_size_mb(dir: &Path) -> f64 {
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            if let Ok(md) = e.metadata() {
                if md.is_file() {
                    total += md.len();
                } else if md.is_dir() {
                    total += (dir_size_mb(&e.path()) * 1024.0 * 1024.0) as u64;
                }
            }
        }
    }
    total as f64 / (1024.0 * 1024.0)
}

#[cfg(windows)]
fn peak_working_set_mb() -> f64 {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct ProcessMemoryCounters {
        cb: u32,
        PageFaultCount: u32,
        PeakWorkingSetSize: usize,
        WorkingSetSize: usize,
        QuotaPeakPagedPoolUsage: usize,
        QuotaPagedPoolUsage: usize,
        QuotaPeakNonPagedPoolUsage: usize,
        QuotaNonPagedPoolUsage: usize,
        PagefileUsage: usize,
        PeakPagefileUsage: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut std::ffi::c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }
    unsafe {
        let mut pmc: ProcessMemoryCounters = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) != 0 {
            return pmc.PeakWorkingSetSize as f64 / (1024.0 * 1024.0);
        }
    }
    0.0
}

#[cfg(not(windows))]
fn peak_working_set_mb() -> f64 {
    if let Ok(s) = fs::read_to_string("/proc/self/status") {
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                if let Some(kb_str) = rest.split_whitespace().next() {
                    if let Ok(kb) = kb_str.parse::<f64>() {
                        return kb / 1024.0;
                    }
                }
            }
        }
    }
    0.0
}

fn flat_rows_count(scale: &str) -> usize {
    match scale {
        "smoke" => 4_000,
        "20mb" => 8_000,
        "250mb" => 100_000,
        "1gb" => 400_000,
        other => panic!("unknown flat scale '{other}'"),
    }
}

fn rel_customers_count(scale: &str) -> usize {
    match scale {
        "smoke" => 500,
        "10k" => 10_000,
        "40k" => 40_000,
        other => panic!("unknown relational scale '{other}'"),
    }
}

fn engine_meta(engine: &str) -> (&'static str, Encoding) {
    match engine {
        "xod-rs-xml" => ("XOD-RS (XML)", Encoding::Xml),
        "xod-rs-json" => ("XOD-RS (JSON)", Encoding::Json),
        "xod-rs-bin" => ("XOD-RS (Binary)", Encoding::Binary),
        other => panic!("unknown engine '{other}'"),
    }
}

fn bench_row_spec() -> TableSpec {
    TableSpec {
        table_name: "XodBench.BenchRow".to_string(),
        entity_name: "BenchRow".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key().autonumber(),
            ColumnSpec::new("Sku", ColumnType::Text).unique(),
            ColumnSpec::new("CategoryId", ColumnType::Int).indexed(),
            ColumnSpec::new("Price", ColumnType::Double),
            ColumnSpec::new("Payload", ColumnType::Text),
        ],
        cascades: Vec::new(),
    }
}

fn rel_specs() -> (TableSpec, TableSpec, TableSpec, TableSpec) {
    let product = TableSpec {
        table_name: "XodBench.Product".to_string(),
        entity_name: "Product".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key(),
            ColumnSpec::new("Sku", ColumnType::Text).unique(),
            ColumnSpec::new("Name", ColumnType::Text),
            ColumnSpec::new("Price", ColumnType::Double),
        ],
        cascades: Vec::new(),
    };
    let customer = TableSpec {
        table_name: "XodBench.Customer".to_string(),
        entity_name: "Customer".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key(),
            ColumnSpec::new("Email", ColumnType::Text).unique(),
            ColumnSpec::new("Name", ColumnType::Text),
            ColumnSpec::new("Country", ColumnType::Text).indexed(),
        ],
        cascades: vec![CascadeRule {
            child_table: "XodBench.Order".to_string(),
            child_fk_column: "CustomerId".to_string(),
        }],
    };
    let order = TableSpec {
        table_name: "XodBench.Order".to_string(),
        entity_name: "Order".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key(),
            ColumnSpec::new("CustomerId", ColumnType::Int).indexed(),
            ColumnSpec::new("OrderDate", ColumnType::Text),
            ColumnSpec::new("Status", ColumnType::Text).indexed(),
        ],
        cascades: vec![CascadeRule {
            child_table: "XodBench.OrderLine".to_string(),
            child_fk_column: "OrderId".to_string(),
        }],
    };
    let line = TableSpec {
        table_name: "XodBench.OrderLine".to_string(),
        entity_name: "OrderLine".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key(),
            ColumnSpec::new("OrderId", ColumnType::Int).indexed(),
            ColumnSpec::new("ProductId", ColumnType::Int).indexed(),
            ColumnSpec::new("Quantity", ColumnType::Int),
            ColumnSpec::new("UnitPrice", ColumnType::Double),
        ],
        cascades: Vec::new(),
    };
    (product, customer, order, line)
}

fn run_flat(encoding: Encoding, scale: &str, dir: &Path) -> Result<BTreeMap<String, f64>, String> {
    let n = flat_rows_count(scale);
    let mut m = BTreeMap::new();
    let pool = payload_pool();

    let rows: Vec<Vec<Option<String>>> = (0..n)
        .map(|i| {
            vec![
                None,
                Some(format!("SKU-{i:07}")),
                Some(((i % CATEGORIES) + 1).to_string()),
                Some(format!("{}", ((i % 500) as f64) * 1.25)),
                Some(pool[i % PAYLOAD_POOL_SIZE].clone()),
            ]
        })
        .collect();

    let db_dir = dir.join("bench.xod");
    let _ = fs::remove_dir_all(&db_dir);
    fs::create_dir_all(&db_dir).map_err(|e| e.to_string())?;

    let eng = PagedEngine::open_or_create(
        FsStorage::new(&db_dir),
        PagedOptions {
            db_name: "bench".to_string(),
            encoding,
            page_size_bytes: PAGE_SIZE_BYTES,
            durability: DurabilityMode::Buffered,
        },
    )
    .map_err(|e| e.to_string())?;
    eng.register_table(bench_row_spec())
        .map_err(|e| e.to_string())?;

    let t0 = Instant::now();
    eng.insert_batch("XodBench.BenchRow", rows)
        .map_err(|e| e.to_string())?;
    eng.flush().map_err(|e| e.to_string())?;
    m.insert("bulkInsertMs".to_string(), t0.elapsed().as_secs_f64() * 1000.0);

    let t0 = Instant::now();
    drop(eng);
    m.insert("closeMs".to_string(), t0.elapsed().as_secs_f64() * 1000.0);
    m.insert("sizeMB".to_string(), dir_size_mb(&db_dir));

    // Cold open + 1 insert + flush
    let extra = vec![
        None,
        Some(format!("SKU-{n:07}")),
        Some("1".to_string()),
        Some("99.99".to_string()),
        Some(pool[n % PAYLOAD_POOL_SIZE].clone()),
    ];
    let t0 = Instant::now();
    let eng = PagedEngine::open_or_create(
        FsStorage::new(&db_dir),
        PagedOptions {
            db_name: "bench".to_string(),
            encoding,
            page_size_bytes: PAGE_SIZE_BYTES,
            durability: DurabilityMode::Buffered,
        },
    )
    .map_err(|e| e.to_string())?;
    eng.register_table(bench_row_spec())
        .map_err(|e| e.to_string())?;
    eng.insert_one("XodBench.BenchRow", extra)
        .map_err(|e| e.to_string())?;
    eng.flush().map_err(|e| e.to_string())?;
    m.insert(
        "coldOpenInsertMs".to_string(),
        t0.elapsed().as_secs_f64() * 1000.0,
    );

    // Warm key range (matched to XodBench Runner.cs: 4096 evenly spaced probes)
    let warm_count = n.min(4096);
    for i in 0..warm_count {
        let warm_id = 1 + ((i as u64 * n as u64) / warm_count as u64) as i64;
        let _ = eng
            .get_by_int_pk("XodBench.BenchRow", warm_id)
            .map_err(|e| e.to_string())?;
    }

    let mut rng = Rng::new(42);
    let ids: Vec<i64> = (0..1000)
        .map(|_| rng.next_range(1, n + 1) as i64)
        .collect();
    let t0 = Instant::now();
    for &id in &ids {
        let row = eng
            .get_by_int_pk("XodBench.BenchRow", id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("PK lookup {id} missing"))?;
        let got: i64 = row
            .get(0)
            .and_then(|s| s.parse().ok())
            .unwrap_or(-1);
        if got != id {
            return Err(format!("PK lookup {id} returned {got}"));
        }
    }
    m.insert(
        "pkLookup1000Ms".to_string(),
        t0.elapsed().as_secs_f64() * 1000.0,
    );

    // Count + Last
    let cnt = eng
        .count("XodBench.BenchRow")
        .map_err(|e| e.to_string())?;
    if cnt != n + 1 {
        return Err(format!("count {cnt} != {}", n + 1));
    }
    let last_r = eng
        .last("XodBench.BenchRow")
        .map_err(|e| e.to_string())?
        .ok_or("last missing")?;
    let last_id: i64 = last_r.get(0).and_then(|s| s.parse().ok()).unwrap_or(-1);
    if last_id != (n + 1) as i64 {
        return Err(format!("last id {last_id} != {}", n + 1));
    }
    let t0 = Instant::now();
    for _ in 0..10 {
        if eng
            .count("XodBench.BenchRow")
            .map_err(|e| e.to_string())?
            != n + 1
        {
            return Err("count mismatch".to_string());
        }
        let lr = eng
            .last("XodBench.BenchRow")
            .map_err(|e| e.to_string())?
            .ok_or("last missing")?;
        if lr.get(0).and_then(|s| s.parse::<usize>().ok()) != Some(n + 1) {
            return Err("last id mismatch".to_string());
        }
    }
    m.insert(
        "countLastMs".to_string(),
        (t0.elapsed().as_secs_f64() * 1000.0) / 10.0,
    );

    // Indexed secondary query x 20
    let _ = eng
        .query_by_int_index("XodBench.BenchRow", 2, 3)
        .map_err(|e| e.to_string())?;
    let expected = 20 * (n / CATEGORIES);
    let mut matched = 0usize;
    let t0 = Instant::now();
    for i in 1..=20i64 {
        let cat = i * 5;
        let list = eng
            .query_by_int_index("XodBench.BenchRow", 2, cat)
            .map_err(|e| e.to_string())?;
        for r in &list {
            let c: i64 = r.get(2).and_then(|s| s.parse().ok()).unwrap_or(-1);
            if c != cat {
                return Err(format!("wrong category {c} != {cat}"));
            }
        }
        matched += list.len();
    }
    m.insert(
        "indexedQuery20Ms".to_string(),
        t0.elapsed().as_secs_f64() * 1000.0,
    );
    if matched != expected {
        return Err(format!("indexed query matched {matched} != {expected}"));
    }

    // Deep page
    let skip = n * 9 / 10;
    let _ = eng
        .page_slice("XodBench.BenchRow", n / 2, 25)
        .map_err(|e| e.to_string())?;
    let t0 = Instant::now();
    for _ in 0..5 {
        let page = eng
            .page_slice("XodBench.BenchRow", skip, 25)
            .map_err(|e| e.to_string())?;
        let first_id: usize = page
            .first()
            .and_then(|r| r.get(0))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let end_id: usize = page
            .last()
            .and_then(|r| r.get(0))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if page.len() != 25 || first_id != skip + 1 || end_id != skip + 25 {
            return Err(format!(
                "deep page invalid: len={} first={first_id} last={end_id}",
                page.len()
            ));
        }
    }
    m.insert(
        "deepPageMs".to_string(),
        (t0.elapsed().as_secs_f64() * 1000.0) / 5.0,
    );

    // Update 100 + Delete 100 + Flush
    let update_ids = distinct_random(&mut rng, 100, 1, n - 200);
    let delete_ids: Vec<i64> = ((n - 150) as i64..(n - 50) as i64).collect();
    let before: f64 = eng
        .get_by_int_pk("XodBench.BenchRow", update_ids[0])
        .map_err(|e| e.to_string())?
        .and_then(|r| r.get(3).and_then(|s| s.parse().ok()))
        .unwrap_or(0.0);

    let t0 = Instant::now();
    for &id in &update_ids {
        eng.update_non_indexed_int_pk("XodBench.BenchRow", id, 3, |val| {
            let cur: f64 = val
                .as_deref()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0.0);
            *val = Some(format!("{}", cur + 10.0));
        })
        .map_err(|e| e.to_string())?;
    }
    eng.delete_by_int_pks("XodBench.BenchRow", &delete_ids)
        .map_err(|e| e.to_string())?;
    eng.flush().map_err(|e| e.to_string())?;
    m.insert(
        "updateDeleteMs".to_string(),
        t0.elapsed().as_secs_f64() * 1000.0,
    );

    if eng.count("XodBench.BenchRow").map_err(|e| e.to_string())? != n + 1 - 100 {
        return Err("count after delete mismatch".to_string());
    }
    let after: f64 = eng
        .get_by_int_pk("XodBench.BenchRow", update_ids[0])
        .map_err(|e| e.to_string())?
        .and_then(|r| r.get(3).and_then(|s| s.parse().ok()))
        .unwrap_or(-1.0);
    if (after - (before + 10.0)).abs() > 1e-6 {
        return Err(format!("update not persisted: {after} vs {}", before + 10.0));
    }
    if eng
        .get_by_int_pk("XodBench.BenchRow", delete_ids[0])
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err("deleted row still present".to_string());
    }

    drop(eng);
    m.insert("peakWorkingSetMB".to_string(), peak_working_set_mb());
    let _ = fs::remove_dir_all(&db_dir);
    Ok(m)
}

struct LoadedOrder {
    row: PagedRow,
    lines: Vec<(PagedRow, PagedRow)>,
}

struct LoadedCustomer {
    row: PagedRow,
    orders: Vec<LoadedOrder>,
}

fn load_customer_graph(
    eng: &PagedEngine<FsStorage>,
    cid: i64,
) -> Result<Option<LoadedCustomer>, String> {
    let Some(cust) = eng
        .get_by_int_pk("XodBench.Customer", cid)
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let orders_rows = eng
        .query_by_int_index("XodBench.Order", 1, cid)
        .map_err(|e| e.to_string())?;
    let mut orders = Vec::with_capacity(orders_rows.len());
    for orow in orders_rows {
        let oid: i64 = orow.get(0).and_then(|s| s.parse().ok()).unwrap_or(0);
        let line_rows = eng
            .query_by_int_index("XodBench.OrderLine", 1, oid)
            .map_err(|e| e.to_string())?;
        let mut lines = Vec::with_capacity(line_rows.len());
        for lrow in line_rows {
            let pid: i64 = lrow.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
            let prod = eng
                .get_by_int_pk("XodBench.Product", pid)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("product {pid} missing"))?;
            lines.push((lrow, prod));
        }
        orders.push(LoadedOrder { row: orow, lines });
    }
    Ok(Some(LoadedCustomer { row: cust, orders }))
}

fn validate_graph(
    g: Option<LoadedCustomer>,
    cid: i64,
    orders_per: usize,
    lines_per: usize,
) -> Result<(), String> {
    let g = g.ok_or_else(|| format!("customer {cid} missing"))?;
    let got_cid: i64 = g.row.get(0).and_then(|s| s.parse().ok()).unwrap_or(-1);
    if got_cid != cid {
        return Err(format!("customer id {got_cid} != {cid}"));
    }
    if g.orders.len() != orders_per {
        return Err(format!("customer {cid} orders {} != {orders_per}", g.orders.len()));
    }
    for o in &g.orders {
        let ocid: i64 = o.row.get(1).and_then(|s| s.parse().ok()).unwrap_or(-1);
        let oid: i64 = o.row.get(0).and_then(|s| s.parse().ok()).unwrap_or(-1);
        if ocid != cid || o.lines.len() != lines_per {
            return Err(format!("order {oid} invalid"));
        }
        for (l, p) in &o.lines {
            let loid: i64 = l.get(1).and_then(|s| s.parse().ok()).unwrap_or(-1);
            let lpid: i64 = l.get(2).and_then(|s| s.parse().ok()).unwrap_or(-1);
            let pid: i64 = p.get(0).and_then(|s| s.parse().ok()).unwrap_or(-1);
            let expected_sku = format!("P-{lpid:06}");
            if loid != oid || pid != lpid || p.get(1) != Some(expected_sku.as_str()) {
                return Err(format!("line/product mismatch on order {oid}"));
            }
        }
    }
    Ok(())
}

fn run_relational(
    encoding: Encoding,
    scale: &str,
    dir: &Path,
) -> Result<BTreeMap<String, f64>, String> {
    const ORDERS_PER: usize = 5;
    const LINES_PER: usize = 4;
    const PRODUCT_COUNT: usize = 2000;

    let c = rel_customers_count(scale);
    let mut m = BTreeMap::new();

    let mut rng_p = Rng::new(77);
    let mut product_prices = Vec::with_capacity(PRODUCT_COUNT);
    let products: Vec<Vec<Option<String>>> = (1..=PRODUCT_COUNT)
        .map(|i| {
            let price = (1.0 + rng_p.next_f64() * 500.0 * 100.0).round() / 100.0;
            product_prices.push(price);
            vec![
                Some(i.to_string()),
                Some(format!("P-{i:06}")),
                Some(format!("Product {} {i}", WORDS[i % WORDS.len()])),
                Some(format!("{price:.2}")),
            ]
        })
        .collect();

    let mut rng_g = Rng::new(99);
    let mut customers = Vec::with_capacity(c);
    let mut orders = Vec::with_capacity(c * ORDERS_PER);
    let mut lines = Vec::with_capacity(c * ORDERS_PER * LINES_PER);
    let mut oid = 0usize;
    let mut lid = 0usize;
    for ci in 1..=c {
        customers.push(vec![
            Some(ci.to_string()),
            Some(format!("customer{ci}@example.com")),
            Some(format!("Customer {ci}")),
            Some(COUNTRIES[ci % COUNTRIES.len()].to_string()),
        ]);
        for _ in 0..ORDERS_PER {
            oid += 1;
            orders.push(vec![
                Some(oid.to_string()),
                Some(ci.to_string()),
                Some(format!("2025-01-01T00:00:00Z+{oid}m")),
                Some(format!("S{:02}", oid % STATUSES)),
            ]);
            for _ in 0..LINES_PER {
                lid += 1;
                let pidx = rng_g.next_usize(PRODUCT_COUNT);
                let pid = pidx + 1;
                let qty = 1 + rng_g.next_usize(10);
                lines.push(vec![
                    Some(lid.to_string()),
                    Some(oid.to_string()),
                    Some(pid.to_string()),
                    Some(qty.to_string()),
                    Some(format!("{:.2}", product_prices[pidx])),
                ]);
            }
        }
    }

    let db_dir = dir.join("rel.xod");
    let _ = fs::remove_dir_all(&db_dir);
    fs::create_dir_all(&db_dir).map_err(|e| e.to_string())?;

    let (p_spec, c_spec, o_spec, l_spec) = rel_specs();
    let eng = PagedEngine::open_or_create(
        FsStorage::new(&db_dir),
        PagedOptions {
            db_name: "rel".to_string(),
            encoding,
            page_size_bytes: PAGE_SIZE_BYTES,
            durability: DurabilityMode::Buffered,
        },
    )
    .map_err(|e| e.to_string())?;
    eng.register_table(p_spec.clone()).map_err(|e| e.to_string())?;
    eng.register_table(c_spec.clone()).map_err(|e| e.to_string())?;
    eng.register_table(o_spec.clone()).map_err(|e| e.to_string())?;
    eng.register_table(l_spec.clone()).map_err(|e| e.to_string())?;

    let t0 = Instant::now();
    eng.insert_batch("XodBench.Product", products)
        .map_err(|e| e.to_string())?;
    eng.flush().map_err(|e| e.to_string())?;
    m.insert(
        "productInsertMs".to_string(),
        t0.elapsed().as_secs_f64() * 1000.0,
    );

    let t0 = Instant::now();
    eng.insert_batch("XodBench.Customer", customers)
        .map_err(|e| e.to_string())?;
    eng.insert_batch("XodBench.Order", orders)
        .map_err(|e| e.to_string())?;
    eng.insert_batch("XodBench.OrderLine", lines)
        .map_err(|e| e.to_string())?;
    eng.flush().map_err(|e| e.to_string())?;
    m.insert(
        "graphInsertMs".to_string(),
        t0.elapsed().as_secs_f64() * 1000.0,
    );

    let counts = (
        eng.count("XodBench.Customer").map_err(|e| e.to_string())?,
        eng.count("XodBench.Order").map_err(|e| e.to_string())?,
        eng.count("XodBench.OrderLine").map_err(|e| e.to_string())?,
    );
    if counts != (c, c * ORDERS_PER, c * ORDERS_PER * LINES_PER) {
        return Err(format!("counts after insert {counts:?}"));
    }

    let t0 = Instant::now();
    drop(eng);
    m.insert("closeMs".to_string(), t0.elapsed().as_secs_f64() * 1000.0);
    m.insert("sizeMB".to_string(), dir_size_mb(&db_dir));

    // Cold open + load graph 1
    let t0 = Instant::now();
    let eng = PagedEngine::open_or_create(
        FsStorage::new(&db_dir),
        PagedOptions {
            db_name: "rel".to_string(),
            encoding,
            page_size_bytes: PAGE_SIZE_BYTES,
            durability: DurabilityMode::Buffered,
        },
    )
    .map_err(|e| e.to_string())?;
    eng.register_table(p_spec).map_err(|e| e.to_string())?;
    eng.register_table(c_spec).map_err(|e| e.to_string())?;
    eng.register_table(o_spec).map_err(|e| e.to_string())?;
    eng.register_table(l_spec).map_err(|e| e.to_string())?;
    let first = load_customer_graph(&eng, 1)?;
    m.insert(
        "coldOpenLoadGraphMs".to_string(),
        t0.elapsed().as_secs_f64() * 1000.0,
    );
    validate_graph(first, 1, ORDERS_PER, LINES_PER)?;

    // Warm 10 graphs, then load 200 distinct random graphs
    for i in 2..=11i64 {
        let _ = load_customer_graph(&eng, i)?;
    }
    let mut rng = Rng::new(7);
    let ids = distinct_random(&mut rng, 200, 1, c + 1);
    let t0 = Instant::now();
    for &id in &ids {
        let g = load_customer_graph(&eng, id)?;
        validate_graph(g, id, ORDERS_PER, LINES_PER)?;
    }
    m.insert(
        "loadGraph200Ms".to_string(),
        t0.elapsed().as_secs_f64() * 1000.0,
    );

    // 10 status queries
    let _ = eng
        .query_by_str_index("XodBench.Order", 3, "S49")
        .map_err(|e| e.to_string())?;
    let per_status = c * ORDERS_PER / STATUSES;
    let t0 = Instant::now();
    for s in 0..10 {
        let status = format!("S{s:02}");
        let list = eng
            .query_by_str_index("XodBench.Order", 3, &status)
            .map_err(|e| e.to_string())?;
        if list.len() != per_status || list.iter().any(|o| o.get(3) != Some(status.as_str())) {
            return Err(format!("status {status}: {} != {per_status}", list.len()));
        }
    }
    m.insert(
        "ordersByStatus10Ms".to_string(),
        t0.elapsed().as_secs_f64() * 1000.0,
    );

    // Update 200 order statuses
    let order_ids = distinct_random(&mut rng, 200, 1, c * ORDERS_PER + 1);
    let t0 = Instant::now();
    for &id in &order_ids {
        eng.update_indexed_col_int_pk("XodBench.Order", id, 3, Some("SHIPPED".to_string()))
            .map_err(|e| e.to_string())?;
    }
    eng.flush().map_err(|e| e.to_string())?;
    m.insert(
        "updateStatus200Ms".to_string(),
        t0.elapsed().as_secs_f64() * 1000.0,
    );
    let shipped = eng
        .query_by_str_index("XodBench.Order", 3, "SHIPPED")
        .map_err(|e| e.to_string())?;
    if shipped.len() != 200 {
        return Err(format!("updated statuses {} != 200", shipped.len()));
    }

    // Cascade delete 100 customers
    let del_ids = distinct_random(&mut rng, 100, 1, c + 1);
    let t0 = Instant::now();
    eng.delete_by_int_pks("XodBench.Customer", &del_ids)
        .map_err(|e| e.to_string())?;
    eng.flush().map_err(|e| e.to_string())?;
    m.insert(
        "cascadeDelete100Ms".to_string(),
        t0.elapsed().as_secs_f64() * 1000.0,
    );

    let left = c - 100;
    let after = (
        eng.count("XodBench.Customer").map_err(|e| e.to_string())?,
        eng.count("XodBench.Order").map_err(|e| e.to_string())?,
        eng.count("XodBench.OrderLine").map_err(|e| e.to_string())?,
    );
    if after != (left, left * ORDERS_PER, left * ORDERS_PER * LINES_PER) {
        return Err(format!("cascade counts {after:?}"));
    }
    if load_customer_graph(&eng, del_ids[0])?.is_some() {
        return Err("deleted customer still exists".to_string());
    }

    drop(eng);
    m.insert("peakWorkingSetMB".to_string(), peak_working_set_mb());
    let _ = fs::remove_dir_all(&db_dir);
    Ok(m)
}

fn percentile(samples: &mut [f32], p: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_unstable_by(|a, b| a.total_cmp(b));
    let idx = ((p * (samples.len() - 1) as f64).round() as usize).min(samples.len() - 1);
    samples[idx] as f64
}

fn run_concurrency(
    encoding: Encoding,
    scale: &str,
    dir: &Path,
) -> Result<BTreeMap<String, f64>, String> {
    let n = flat_rows_count(scale);
    let mut m = BTreeMap::new();
    let pool = payload_pool();

    let rows: Vec<Vec<Option<String>>> = (0..n)
        .map(|i| {
            vec![
                None,
                Some(format!("SKU-{i:07}")),
                Some(((i % CATEGORIES) + 1).to_string()),
                Some(format!("{}", ((i % 500) as f64) * 1.25)),
                Some(pool[i % PAYLOAD_POOL_SIZE].clone()),
            ]
        })
        .collect();

    let db_dir = dir.join("conc.xod");
    let _ = fs::remove_dir_all(&db_dir);
    fs::create_dir_all(&db_dir).map_err(|e| e.to_string())?;

    {
        let setup = PagedEngine::open_or_create(
            FsStorage::new(&db_dir),
            PagedOptions {
                db_name: "bench".to_string(),
                encoding,
                page_size_bytes: PAGE_SIZE_BYTES,
                durability: DurabilityMode::Buffered,
            },
        )
        .map_err(|e| e.to_string())?;
        setup
            .register_table(bench_row_spec())
            .map_err(|e| e.to_string())?;
        setup
            .insert_batch("XodBench.BenchRow", rows)
            .map_err(|e| e.to_string())?;
        setup.flush().map_err(|e| e.to_string())?;
    }

    let eng = Arc::new(
        PagedEngine::open_or_create(
            FsStorage::new(&db_dir),
            PagedOptions {
                db_name: "bench".to_string(),
                encoding,
                page_size_bytes: PAGE_SIZE_BYTES,
                durability: DurabilityMode::Immediate,
            },
        )
        .map_err(|e| e.to_string())?,
    );
    eng.register_table(bench_row_spec())
        .map_err(|e| e.to_string())?;

    // Warm 1000 random reads (matched to XodBench Runner.cs)
    let mut warm_rng = Rng::new(5);
    for _ in 0..1000 {
        let id = warm_rng.next_range(1, n + 1) as i64;
        let _ = eng
            .get_by_int_pk("XodBench.BenchRow", id)
            .map_err(|e| e.to_string())?;
    }

    for readers in [1usize, 4, 8] {
        let stop = Arc::new(AtomicBool::new(false));
        let errors = Arc::new(AtomicUsize::new(0));
        let first_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let barrier = Arc::new(Barrier::new(readers + 2));

        let mut reader_handles = Vec::with_capacity(readers);
        for t in 0..readers {
            let e = Arc::clone(&eng);
            let s = Arc::clone(&stop);
            let err_c = Arc::clone(&errors);
            let ferr = Arc::clone(&first_err);
            let bar = Arc::clone(&barrier);
            reader_handles.push(std::thread::spawn(move || {
                let mut rng = Rng::new(1000 + t as u64);
                let mut ops = 0u64;
                let mut samples: Vec<f32> = Vec::with_capacity(1 << 18);
                bar.wait();
                while !s.load(Ordering::Relaxed) {
                    let id = rng.next_range(1, n + 1) as i64;
                    let t0 = Instant::now();
                    match e.get_by_int_pk("XodBench.BenchRow", id) {
                        Ok(Some(r)) => {
                            let us = t0.elapsed().as_secs_f64() * 1_000_000.0;
                            let got: i64 =
                                r.get(0).and_then(|v| v.parse().ok()).unwrap_or(-1);
                            if got != id {
                                if err_c.fetch_add(1, Ordering::Relaxed) == 0 {
                                    *ferr.lock().unwrap() =
                                        Some(format!("read {id} returned {got}"));
                                }
                            } else {
                                ops += 1;
                                if samples.len() < (1 << 20) {
                                    samples.push(us as f32);
                                }
                            }
                        }
                        Ok(None) => {
                            if err_c.fetch_add(1, Ordering::Relaxed) == 0 {
                                *ferr.lock().unwrap() = Some(format!("read {id} returned None"));
                            }
                        }
                        Err(ex) => {
                            if err_c.fetch_add(1, Ordering::Relaxed) == 0 {
                                *ferr.lock().unwrap() = Some(ex.to_string());
                            }
                        }
                    }
                }
                (ops, samples)
            }));
        }

        let writer_handle = {
            let e = Arc::clone(&eng);
            let s = Arc::clone(&stop);
            let err_c = Arc::clone(&errors);
            let ferr = Arc::clone(&first_err);
            let bar = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let mut rng = Rng::new(999);
                let mut ops = 0u64;
                let mut samples: Vec<f32> = Vec::with_capacity(1 << 16);
                bar.wait();
                while !s.load(Ordering::Relaxed) {
                    let id = rng.next_range(1, n + 1) as i64;
                    let t0 = Instant::now();
                    let res = e.update_non_indexed_int_pk("XodBench.BenchRow", id, 3, |val| {
                        let cur: f64 = val
                            .as_deref()
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(0.0);
                        *val = Some(format!("{}", cur + 1.0));
                    });
                    let us = t0.elapsed().as_secs_f64() * 1_000_000.0;
                    match res {
                        Ok(true) => {
                            ops += 1;
                            if samples.len() < (1 << 20) {
                                samples.push(us as f32);
                            }
                        }
                        Ok(false) => {
                            if err_c.fetch_add(1, Ordering::Relaxed) == 0 {
                                *ferr.lock().unwrap() = Some(format!("update {id} missing"));
                            }
                        }
                        Err(ex) => {
                            if err_c.fetch_add(1, Ordering::Relaxed) == 0 {
                                *ferr.lock().unwrap() = Some(ex.to_string());
                            }
                        }
                    }
                }
                (ops, samples)
            })
        };

        barrier.wait();
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_secs(5));
        stop.store(true, Ordering::Relaxed);

        let mut total_reads = 0u64;
        let mut all_read_samples = Vec::new();
        for h in reader_handles {
            let (ops, sam) = h.join().unwrap();
            total_reads += ops;
            all_read_samples.extend(sam);
        }
        let (total_writes, mut write_samples) = writer_handle.join().unwrap();
        let secs = t0.elapsed().as_secs_f64();

        let err_count = errors.load(Ordering::Relaxed);
        if err_count > 0 {
            let msg = first_err.lock().unwrap().clone().unwrap_or_default();
            return Err(format!("{err_count} errors with {readers} readers: {msg}"));
        }

        let p = format!("r{readers}_");
        m.insert(format!("{p}readsPerSec"), total_reads as f64 / secs);
        m.insert(format!("{p}writesPerSec"), total_writes as f64 / secs);
        m.insert(format!("{p}readP50Us"), percentile(&mut all_read_samples, 0.50));
        m.insert(format!("{p}readP99Us"), percentile(&mut all_read_samples, 0.99));
        m.insert(format!("{p}writeP50Us"), percentile(&mut write_samples, 0.50));
        m.insert(format!("{p}writeP99Us"), percentile(&mut write_samples, 0.99));
    }

    drop(eng);
    m.insert("peakWorkingSetMB".to_string(), peak_working_set_mb());
    let _ = fs::remove_dir_all(&db_dir);
    Ok(m)
}

fn capture_stamp() -> RunStamp {
    let commit = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    let dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let captured = format_utc_iso(secs);

    RunStamp {
        Tool: "XodBench-rs v1".to_string(),
        LibraryVersion: env!("CARGO_PKG_VERSION").to_string(),
        GitCommit: commit,
        GitWorkingTree: if dirty { "dirty" } else { "clean" }.to_string(),
        DotnetRuntime: "Rust".to_string(),
        CapturedAtUtc: captured,
    }
}

fn format_utc_iso(epoch_secs: u64) -> String {
    // Civil date from days since 1970-01-01 (Howard Hinnant algorithm)
    let days = (epoch_secs / 86_400) as i64;
    let rem = epoch_secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Executes a single isolated benchmark run in the current worker process and prints JSON to stdout.
pub fn run_worker(engine: &str, suite: &str, scale: &str, iteration: usize) -> RunResult {
    let (label, encoding) = engine_meta(engine);
    let stamp = capture_stamp();
    let pid = std::process::id();
    let work_dir = std::env::temp_dir().join(format!("xod_rs_bench_{pid}_{engine}_{suite}_{scale}"));
    let _ = fs::remove_dir_all(&work_dir);
    let _ = fs::create_dir_all(&work_dir);

    let outcome = match suite {
        "flat" => run_flat(encoding, scale, &work_dir),
        "relational" => run_relational(encoding, scale, &work_dir),
        "concurrency" => run_concurrency(encoding, scale, &work_dir),
        other => Err(format!("unknown suite '{other}'")),
    };

    let _ = fs::remove_dir_all(&work_dir);

    match outcome {
        Ok(metrics) => RunResult {
            Engine: engine.to_string(),
            EngineLabel: label.to_string(),
            Suite: suite.to_string(),
            Scale: scale.to_string(),
            Iteration: iteration,
            Metrics: metrics,
            Stamp: stamp,
            Error: None,
        },
        Err(err) => RunResult {
            Engine: engine.to_string(),
            EngineLabel: label.to_string(),
            Suite: suite.to_string(),
            Scale: scale.to_string(),
            Iteration: iteration,
            Metrics: BTreeMap::new(),
            Stamp: stamp,
            Error: Some(err),
        },
    }
}

/// Orchestrates isolated worker processes across engines, suites, scales, and rotated iterations.
pub fn run_orchestrator(
    iterations: usize,
    smoke: bool,
    only_suite: Option<&str>,
    out_path: Option<&Path>,
) -> Result<Vec<RunResult>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let engines = ["xod-rs-xml", "xod-rs-json", "xod-rs-bin"];
    let all_jobs: Vec<(&str, &str)> = if smoke {
        vec![
            ("flat", "smoke"),
            ("relational", "smoke"),
            ("concurrency", "smoke"),
        ]
    } else {
        vec![
            ("flat", "250mb"),
            ("flat", "1gb"),
            ("relational", "10k"),
            ("relational", "40k"),
            ("concurrency", "250mb"),
        ]
    };
    let jobs: Vec<(&str, &str)> = all_jobs
        .into_iter()
        .filter(|(s, _)| only_suite.map_or(true, |want| want == *s))
        .collect();

    let mut results = Vec::new();
    for (suite, scale) in jobs {
        for iter in 1..=iterations {
            for idx in 0..engines.len() {
                let engine = engines[(idx + iter - 1) % engines.len()];
                eprint!("[xodbench] {suite}/{scale} iter {iter}/{iterations} {engine} ... ");
                let output = Command::new(&exe)
                    .args([
                        "xodbench-worker",
                        engine,
                        suite,
                        scale,
                        &iter.to_string(),
                    ])
                    .output()
                    .map_err(|e| format!("failed spawning worker: {e}"))?;
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(format!("worker failed ({engine} {suite}/{scale}): {stderr}"));
                }
                let stdout = String::from_utf8_lossy(&output.stdout);
                let run: RunResult = serde_json::from_str(&stdout).map_err(|e| {
                    format!("invalid worker json ({engine} {suite}/{scale}): {e}\n{stdout}")
                })?;
                if let Some(ref err) = run.Error {
                    eprintln!("ERROR: {err}");
                    return Err(format!("benchmark validation failed: {err}"));
                }
                if let Some(v) = run.Metrics.get("bulkInsertMs") {
                    eprintln!(
                        "bulk={v:.1}ms cold={:.1}ms pk1000={:.2}ms deep={:.2}ms",
                        run.Metrics.get("coldOpenInsertMs").copied().unwrap_or(0.0),
                        run.Metrics.get("pkLookup1000Ms").copied().unwrap_or(0.0),
                        run.Metrics.get("deepPageMs").copied().unwrap_or(0.0),
                    );
                } else if let Some(v) = run.Metrics.get("graphInsertMs") {
                    eprintln!(
                        "graph={v:.1}ms load200={:.1}ms cascade={:.1}ms",
                        run.Metrics.get("loadGraph200Ms").copied().unwrap_or(0.0),
                        run.Metrics.get("cascadeDelete100Ms").copied().unwrap_or(0.0),
                    );
                } else if let Some(v) = run.Metrics.get("r8_readsPerSec") {
                    eprintln!(
                        "r8_reads={v:.0}/s r8_writes={:.0}/s p99={:.1}us",
                        run.Metrics.get("r8_writesPerSec").copied().unwrap_or(0.0),
                        run.Metrics.get("r8_readP99Us").copied().unwrap_or(0.0),
                    );
                } else {
                    eprintln!("ok");
                }
                results.push(run);
            }
        }
    }

    if let Some(path) = out_path {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(&results).map_err(|e| e.to_string())?;
        fs::write(path, format!("{json}\n")).map_err(|e| e.to_string())?;
        eprintln!("[xodbench] wrote {} runs to {}", results.len(), path.display());
    }

    Ok(results)
}
