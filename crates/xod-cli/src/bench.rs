use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use serde::Serialize;
use xod_core::{
    pack_xodx, ColumnType, Database, DatabaseBuilder, Encoding, OpenOptions, WriteOptions,
    ZipStorage,
};
use xod_fs::{open_dir, FsStorage};

#[derive(Debug, Serialize)]
pub struct FormatBench {
    pub encoding: &'static str,
    pub rows: usize,
    pub disk_kb: f64,
    pub write_ms: f64,
    pub open_ms: f64,
    pub verify_index_ms: f64,
    pub pack_xodx_ms: f64,
    pub xodx_kb: f64,
    pub open_xodx_ms: f64,
    pub sql_point_ms: f64,
    pub sql_filter_ms: f64,
    pub sql_group_by_ms: f64,
    pub sql_top_n_ms: f64,
}

fn build_dataset(rows: usize) -> DatabaseBuilder {
    let mut builder = DatabaseBuilder::new();
    let mut schema = BTreeMap::new();
    schema.insert("Id".to_string(), ColumnType::Int);
    schema.insert("Sku".to_string(), ColumnType::Text);
    schema.insert("Category".to_string(), ColumnType::Text);
    schema.insert("Price".to_string(), ColumnType::Decimal);
    schema.insert("Active".to_string(), ColumnType::Bool);

    builder.define_table(
        "Bench.Item",
        "Item",
        schema,
        vec!["Id".to_string(), "Sku".to_string(), "Category".to_string()],
    );

    let categories = ["kitchen", "office", "garden", "toys", "electronics"];
    for i in 1..=rows {
        let cat = categories[i % categories.len()];
        let price = format!("{}.{:02}", (i % 200) + 1, (i * 17) % 100);
        builder.insert_row(
            "Bench.Item",
            vec![
                ("Id".to_string(), Some(i.to_string())),
                ("Sku".to_string(), Some(format!("SKU-{i:06}"))),
                ("Category".to_string(), Some(cat.to_string())),
                ("Price".to_string(), Some(price)),
                (
                    "Active".to_string(),
                    Some(if i % 5 != 0 { "true" } else { "false" }.to_string()),
                ),
            ],
        );
    }
    builder
}

fn dir_size_bytes(dir: &PathBuf) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len() as usize)
        .sum()
}

fn median_ms(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    samples[samples.len() / 2]
}

fn bench_query(db: &Database, sql: &str, rounds: usize) -> f64 {
    // 1 warmup + `rounds` timed
    let _ = db.query(sql, None).unwrap();
    let mut samples = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let t0 = Instant::now();
        let res = db.query(sql, None).unwrap();
        std::hint::black_box(&res);
        samples.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    median_ms(samples)
}

pub fn run_bench(rows: usize) -> Vec<FormatBench> {
    let builder = build_dataset(rows);
    let tmp_root = std::env::temp_dir().join("xod_rs_bench");
    let _ = fs::remove_dir_all(&tmp_root);
    fs::create_dir_all(&tmp_root).unwrap();

    let mut results = Vec::new();

    for (label, encoding) in [
        ("xml", Encoding::Xml),
        ("json", Encoding::Json),
        ("binary", Encoding::Binary),
    ] {
        let dir = tmp_root.join(label);

        // Write benchmark (3 rounds, take median)
        let mut write_samples = Vec::new();
        for r in 0..3 {
            let _ = fs::remove_dir_all(&dir);
            let mut storage = FsStorage::new(&dir);
            let t0 = Instant::now();
            builder
                .write_to(
                    &mut storage,
                    &WriteOptions {
                        encoding,
                        page_size: 500,
                        db_name: "bench".to_string(),
                        generation: (r + 1) as i64,
                    },
                )
                .unwrap();
            write_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        let disk_kb = dir_size_bytes(&dir) as f64 / 1024.0;

        // Open benchmark (5 rounds, take median)
        let mut open_samples = Vec::new();
        let mut last_db = None;
        for _ in 0..5 {
            let t0 = Instant::now();
            let db = open_dir(&dir, OpenOptions::default()).unwrap();
            open_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
            last_db = Some(db);
        }
        let db = last_db.unwrap();

        // Index verify benchmark (3 rounds)
        let mut verify_samples = Vec::new();
        for _ in 0..3 {
            let t0 = Instant::now();
            let rep = db.verify_indexes(None);
            assert!(rep.is_ok(), "index verification failed: {:?}", rep.problems);
            verify_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        }

        // Pack & open .xodx benchmark
        let fs_storage = FsStorage::new(&dir);
        let t_pack = Instant::now();
        let xodx_bytes = pack_xodx(&fs_storage).unwrap();
        let pack_xodx_ms = t_pack.elapsed().as_secs_f64() * 1000.0;
        let xodx_kb = xodx_bytes.len() as f64 / 1024.0;

        let mut xodx_open_samples = Vec::new();
        for _ in 0..5 {
            let t0 = Instant::now();
            let zs = ZipStorage::from_bytes(&xodx_bytes).unwrap();
            let zdb = Database::open(&zs, OpenOptions::default()).unwrap();
            std::hint::black_box(&zdb);
            xodx_open_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        }

        // SQL benchmarks
        let mid_id = rows / 2;
        let sql_point_ms = bench_query(
            &db,
            &format!("SELECT Id, Sku, Price FROM Item WHERE Id = {mid_id}"),
            5,
        );
        let sql_filter_ms = bench_query(
            &db,
            "SELECT Id, Sku FROM Item WHERE Category = 'kitchen' AND Price >= 150",
            5,
        );
        let sql_group_by_ms = bench_query(
            &db,
            "SELECT Category, COUNT(*) AS n, SUM(Price) AS total, AVG(Price) AS avg_p FROM Item GROUP BY Category ORDER BY Category",
            5,
        );
        let sql_top_n_ms = bench_query(
            &db,
            "SELECT Id, Sku, Price FROM Item ORDER BY Price DESC, Id LIMIT 20",
            5,
        );

        results.push(FormatBench {
            encoding: label,
            rows,
            disk_kb: (disk_kb * 10.0).round() / 10.0,
            write_ms: (median_ms(write_samples) * 100.0).round() / 100.0,
            open_ms: (median_ms(open_samples) * 100.0).round() / 100.0,
            verify_index_ms: (median_ms(verify_samples) * 100.0).round() / 100.0,
            pack_xodx_ms: (pack_xodx_ms * 100.0).round() / 100.0,
            xodx_kb: (xodx_kb * 10.0).round() / 10.0,
            open_xodx_ms: (median_ms(xodx_open_samples) * 100.0).round() / 100.0,
            sql_point_ms: (sql_point_ms * 100.0).round() / 100.0,
            sql_filter_ms: (sql_filter_ms * 100.0).round() / 100.0,
            sql_group_by_ms: (sql_group_by_ms * 100.0).round() / 100.0,
            sql_top_n_ms: (sql_top_n_ms * 100.0).round() / 100.0,
        });
    }

    let _ = fs::remove_dir_all(&tmp_root);
    results
}
