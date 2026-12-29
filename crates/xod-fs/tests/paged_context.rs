use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use xod_core::{define_xod_entity, DurabilityMode, Encoding, OpenOptions, PagedOptions};
use xod_fs::{open_dir, XodPagedContext};

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

fn temp_dir(prefix: &str) -> PathBuf {
    let n = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "xod_rs_paged_ctx_{prefix}_{}_{}",
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    dir
}

define_xod_entity!(
    #[derive(Debug, Clone, PartialEq)]
    struct Product => "Shop.Product" {
        id: i64 => "Id" [key, autonumber],
        sku: String => "Sku" [required, unique],
        name: String => "Name" [required],
        category: Option<String> => "Category" [indexed],
        price: Option<f64> => "Price",
        active: bool => "Active" [indexed],
    }
);

define_xod_entity!(
    #[derive(Debug, Clone, PartialEq)]
    struct Tag => "Shop.Tag" {
        code: String => "Code" [key, required],
        label: String => "Label" [required],
    }
);

define_xod_entity!(
    #[derive(Debug, Clone, PartialEq)]
    struct Article => "Blog.Article" {
        id: i64 => "Id" [key, autonumber],
        slug: String => "Slug" [required, unique],
        body: String => "Body" [required],
    }
);

#[test]
fn typed_crud_roundtrip_and_cross_reader_interop_all_formats() {
    for (label, ext, enc) in [
        ("xml", "xod", Encoding::Xml),
        ("json", "xodj", Encoding::Json),
        ("binary", "xodb", Encoding::Binary),
    ] {
        let dir = temp_dir(label);
        let root_path = dir.join(format!("shop.{ext}"));

        {
            let ctx = XodPagedContext::open(&root_path).unwrap();

            // Empty database queries return cleanly without creating empty tables.
            assert_eq!(ctx.count::<Product>(), 0);
            assert!(ctx.select::<Product>().unwrap().is_empty());
            assert!(ctx.find_by_int_pk::<Product>(1).unwrap().is_none());
            assert!(ctx.find_by_pk::<Product>("1").unwrap().is_none());

            // Single insert returns a row code ("<page>.r<row>").
            let code1 = ctx
                .insert(&Product {
                    id: 0,
                    sku: "SKU-001".into(),
                    name: "Kettle".into(),
                    category: Some("Kitchen".into()),
                    price: Some(49.5),
                    active: true,
                })
                .unwrap();
            assert!(
                code1.contains(".r"),
                "expected row code like p00010001.r1, got {code1}"
            );

            // Bulk insert_range returns inserted count.
            let added = ctx
                .insert_range(&[
                    Product {
                        id: 0,
                        sku: "SKU-002".into(),
                        name: "Mug".into(),
                        category: Some("Kitchen".into()),
                        price: None,
                        active: true,
                    },
                    Product {
                        id: 0,
                        sku: "SKU-003".into(),
                        name: "Desk Lamp".into(),
                        category: Some("Office".into()),
                        price: Some(85.0),
                        active: false,
                    },
                    Product {
                        id: 0,
                        sku: "SKU-004".into(),
                        name: "Notebook".into(),
                        category: None,
                        price: Some(12.25),
                        active: true,
                    },
                ])
                .unwrap();
            assert_eq!(added, 3);
            assert_eq!(ctx.count::<Product>(), 4);

            // Validation: [required] and [unique] violations leave state intact.
            assert!(ctx
                .insert(&Product {
                    id: 0,
                    sku: "SKU-001".into(),
                    name: "Dup".into(),
                    category: None,
                    price: None,
                    active: true,
                })
                .is_err());
            assert!(ctx
                .insert(&Product {
                    id: 0,
                    sku: "SKU-005".into(),
                    name: String::new(),
                    category: None,
                    price: None,
                    active: true,
                })
                .is_err());
            assert!(ctx
                .insert_range(&[
                    Product {
                        id: 0,
                        sku: "SKU-NEW".into(),
                        name: "Valid".into(),
                        category: None,
                        price: None,
                        active: true,
                    },
                    Product {
                        id: 0,
                        sku: "SKU-002".into(),
                        name: "Duplicate in batch".into(),
                        category: None,
                        price: None,
                        active: true,
                    },
                ])
                .is_err());
            assert_eq!(ctx.count::<Product>(), 4);

            // Point lookups (both integer and string PK paths).
            let p1 = ctx.find_by_int_pk::<Product>(1).unwrap().unwrap();
            assert_eq!(p1.sku, "SKU-001");
            assert_eq!(p1.name, "Kettle");
            assert_eq!(p1.price, Some(49.5));

            let p3 = ctx.find_by_pk::<Product>("3").unwrap().unwrap();
            assert_eq!(p3.sku, "SKU-003");
            assert!(!p3.active);
            assert!(ctx.find_by_pk::<Product>("not-a-num").unwrap().is_none());

            // select, query, find.
            let all = ctx.select::<Product>().unwrap();
            assert_eq!(all.len(), 4);
            let active = ctx.query::<Product, _>(|p| p.active).unwrap();
            assert_eq!(active.len(), 3);
            let found_mug = ctx
                .find::<Product, _>(|p| p.sku == "SKU-002")
                .unwrap()
                .unwrap();
            assert_eq!(found_mug.id, 2);
            assert_eq!(found_mug.price, None);

            // String-PK entity CRUD.
            let tcode = ctx
                .insert(&Tag {
                    code: "rust".into(),
                    label: "Rust".into(),
                })
                .unwrap();
            assert!(tcode.contains(".r"));
            ctx.insert_range(&[
                Tag {
                    code: "db".into(),
                    label: "Database".into(),
                },
                Tag {
                    code: "wasm".into(),
                    label: "WebAssembly".into(),
                },
            ])
            .unwrap();
            assert_eq!(ctx.count::<Tag>(), 3);
            let mut db_tag = ctx.find_by_pk::<Tag>("db").unwrap().unwrap();
            assert_eq!(db_tag.label, "Database");
            db_tag.label = "Embedded DB".into();
            assert!(ctx.update(&db_tag).unwrap());
            assert_eq!(
                ctx.find_by_pk::<Tag>("db").unwrap().unwrap().label,
                "Embedded DB"
            );
            assert_eq!(
                ctx.delete(&Tag {
                    code: "wasm".into(),
                    label: String::new(),
                })
                .unwrap(),
                1
            );
            assert_eq!(ctx.count::<Tag>(), 2);
            assert!(ctx.find_by_pk::<Tag>("wasm").unwrap().is_none());

            // Flush once, then do post-flush delta updates & deletes before Drop.
            ctx.flush().unwrap();

            // Update indexed (sku, category, active) and non-indexed (name, price) columns.
            let mut updated_kettle = p1.clone();
            updated_kettle.sku = "SKU-001-PRO".into();
            updated_kettle.name = "Steel Kettle".into();
            updated_kettle.category = Some("Premium".into());
            updated_kettle.price = Some(79.95);
            updated_kettle.active = false;
            assert!(ctx.update(&updated_kettle).unwrap());

            // Updating a non-existent PK returns Ok(false).
            assert!(!ctx
                .update(&Product {
                    id: 999,
                    sku: "SKU-999".into(),
                    name: "Ghost".into(),
                    category: None,
                    price: None,
                    active: false,
                })
                .unwrap());

            // Delete existing row returns 1; deleting again returns 0.
            assert_eq!(ctx.delete(&p3).unwrap(), 1);
            assert_eq!(ctx.delete(&p3).unwrap(), 0);
            assert_eq!(ctx.count::<Product>(), 3);
            assert!(ctx.find_by_int_pk::<Product>(3).unwrap().is_none());

            // Intentionally do NOT call ctx.flush() here: Drop must flush buffered deltas.
        }

        // Reopen with XodPagedContext (from folder path) and verify persisted state.
        {
            let ctx2 = XodPagedContext::open(&dir).unwrap();
            assert_eq!(ctx2.count::<Product>(), 3);
            assert_eq!(ctx2.count::<Tag>(), 2);

            let p1 = ctx2.find_by_int_pk::<Product>(1).unwrap().unwrap();
            assert_eq!(p1.sku, "SKU-001-PRO");
            assert_eq!(p1.name, "Steel Kettle");
            assert_eq!(p1.category.as_deref(), Some("Premium"));
            assert_eq!(p1.price, Some(79.95));
            assert!(!p1.active);
            assert!(ctx2.find_by_int_pk::<Product>(3).unwrap().is_none());

            let db_tag = ctx2.find_by_pk::<Tag>("db").unwrap().unwrap();
            assert_eq!(db_tag.label, "Embedded DB");
        }

        // Cross-reader interop: standard Database::open + verify_indexes(None) + SQL!
        let db = open_dir(&dir, OpenOptions::default()).unwrap();
        assert_eq!(db.encoding, enc);
        let report = db.verify_indexes(None);
        assert!(
            report.is_ok(),
            "{label}: verify_indexes failed: {:?}",
            report.problems
        );
        let products = db.select::<Product>().unwrap();
        assert_eq!(products.len(), 3);
        assert_eq!(products[0].sku, "SKU-001-PRO");
        assert_eq!(products[0].name, "Steel Kettle");

        let tags = db.select::<Tag>().unwrap();
        assert_eq!(tags.len(), 2);

        let sql_res = db
            .query("SELECT Name FROM \"Shop.Product\" WHERE Id = 1", None)
            .unwrap();
        assert_eq!(
            sql_res.rows[0][0].to_json(),
            serde_json::json!("Steel Kettle")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn lazy_page_loading_loads_only_single_target_page() {
    let dir = temp_dir("lazy");
    let opts = PagedOptions {
        db_name: "articles".into(),
        encoding: Encoding::Xml,
        page_size_bytes: 4096,
        durability: DurabilityMode::Buffered,
    };

    let total_pages = {
        let ctx = XodPagedContext::open_with_options(&dir, opts.clone()).unwrap();
        let body = "x".repeat(160);
        let batch: Vec<Article> = (1..=200)
            .map(|i| Article {
                id: 0,
                slug: format!("article-{i:04}"),
                body: format!("{body}-{i}"),
            })
            .collect();
        assert_eq!(ctx.insert_range(&batch).unwrap(), 200);
        ctx.flush().unwrap();
        ctx.table_page_count("Blog.Article")
    };
    assert!(
        total_pages >= 5,
        "expected at least 5 pages to test lazy loading, got {total_pages}"
    );

    // Reopen lazily: zero .xpag pages loaded until queried.
    let ctx = XodPagedContext::open_with_options(&dir, opts).unwrap();
    assert_eq!(ctx.pages_loaded(), 0, "open must not eagerly load pages");
    assert_eq!(ctx.table_page_count("Blog.Article"), total_pages);

    // O(1) metadata count does not load any page.
    assert_eq!(ctx.count::<Article>(), 200);
    assert_eq!(ctx.pages_loaded(), 0, "count must not load pages");

    // Indexed integer PK lookup loads ONLY the single page containing id 150.
    let a150 = ctx.find_by_int_pk::<Article>(150).unwrap().unwrap();
    assert_eq!(a150.id, 150);
    assert_eq!(a150.slug, "article-0150");
    assert_eq!(
        ctx.pages_loaded(),
        1,
        "find_by_int_pk must load only 1 of {total_pages} pages"
    );

    // Looking up the same row via find_by_pk hits the already-cached page.
    let a150_str = ctx.find_by_pk::<Article>("150").unwrap().unwrap();
    assert_eq!(a150_str, a150);
    assert_eq!(ctx.pages_loaded(), 1);

    // Early-exit find() matching id 1 loads page 0 and stops without loading remaining pages.
    let a1 = ctx.find::<Article, _>(|a| a.id == 1).unwrap().unwrap();
    assert_eq!(a1.slug, "article-0001");
    assert_eq!(
        ctx.pages_loaded(),
        2,
        "find() should stop as soon as match is found"
    );

    drop(ctx);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_multithreaded_reads_via_arc_engine() {
    let dir = temp_dir("threads");
    let opts = PagedOptions {
        db_name: "mt".into(),
        encoding: Encoding::Binary,
        page_size_bytes: 4096,
        durability: DurabilityMode::Immediate,
    };

    {
        let ctx = XodPagedContext::open_with_options(&dir, opts.clone()).unwrap();
        let rows: Vec<Article> = (1..=160)
            .map(|i| Article {
                id: 0,
                slug: format!("post-{i:04}"),
                body: format!("content payload number {i} with padding {}", "p".repeat(80)),
            })
            .collect();
        ctx.insert_range(&rows).unwrap();
    }

    let ctx = XodPagedContext::open_with_options(&dir, opts).unwrap();
    assert_eq!(ctx.pages_loaded(), 0);

    let mut handles = Vec::new();
    for worker in 0..6 {
        let eng = ctx.engine();
        handles.push(std::thread::spawn(move || {
            assert_eq!(eng.count_entities::<Article>(), 160);
            for round in 0..40 {
                let id = ((worker * 29 + round * 7) % 160 + 1) as i64;
                let row = eng.find_by_int_pk::<Article>(id).unwrap().unwrap();
                assert_eq!(row.id, id);
                assert_eq!(row.slug, format!("post-{id:04}"));

                let via_str = eng
                    .find_by_pk::<Article>(&id.to_string())
                    .unwrap()
                    .unwrap();
                assert_eq!(via_str, row);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    drop(ctx);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn exclusive_fs_lock_blocks_second_open_until_drop() {
    let dir = temp_dir("lock");
    let db_path = dir.join("locked.xod");

    {
        let ctx = XodPagedContext::open(&db_path).unwrap();
        assert!(
            XodPagedContext::open(&db_path).is_err(),
            "second XodPagedContext::open must fail while lock is held"
        );
        assert!(
            XodPagedContext::open(&dir).is_err(),
            "second open via directory path must also fail while lock is held"
        );

        ctx.insert(&Tag {
            code: "k1".into(),
            label: "First".into(),
        })
        .unwrap();
        // Drop flushes buffered write before releasing lock.
    }

    // After drop, reopening succeeds and reads the flushed row.
    let ctx2 = XodPagedContext::open(&db_path).unwrap();
    let tag = ctx2.find_by_pk::<Tag>("k1").unwrap().unwrap();
    assert_eq!(tag.label, "First");
    drop(ctx2);

    let _ = fs::remove_dir_all(&dir);
}
