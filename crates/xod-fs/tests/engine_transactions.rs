use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use xod_core::{
    recover_storage, CascadeRule, ColumnSpec, ColumnType, CryptoHash, CryptoSpec, Database,
    DurabilityMode, Encoding, EngineOptions, MemoryStorage, OpenOptions, Result, StorageBackend,
    TableSpec, WritableStorage, XodEngine, XodError,
};
use xod_fs::{backup_dir, open_dir, FsLock, FsStorage};

fn xod2_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("xod2")
}

fn fields(pairs: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.map(str::to_string)))
        .collect()
}

#[test]
fn crud_autonumber_constraints_crypto_and_delta_index_roundtrip() {
    let mem = MemoryStorage::new();
    let mut eng = XodEngine::open_or_create(
        mem,
        EngineOptions {
            db_name: "crud".to_string(),
            encoding: Encoding::Xml,
            page_size: 3,
            durability: DurabilityMode::Immediate,
            application_key: Some("my-app-secret".to_string()),
            ..Default::default()
        },
    )
    .unwrap();

    eng.register_table(TableSpec {
        table_name: "App.User".to_string(),
        entity_name: "User".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key().autonumber(),
            ColumnSpec::new("Uid", ColumnType::Uuid).autonumber().unique(),
            ColumnSpec::new("Email", ColumnType::Text).required().unique(),
            ColumnSpec::new("PasswordHash", ColumnType::Text)
                .crypto(CryptoSpec::Hash(CryptoHash::Sha256)),
            ColumnSpec::new("ApiKey", ColumnType::Text).crypto(CryptoSpec::Aes256),
            ColumnSpec::new("Role", ColumnType::Text).indexed(),
        ],
        cascades: vec![],
    })
    .unwrap();

    // 1. Insert valid rows (auto-number Id + Uid, hash PasswordHash, encrypt ApiKey)
    eng.insert_raw(
        "User",
        fields(&[
            ("Email", Some("alice@example.com")),
            ("PasswordHash", Some("pw-alice")),
            ("ApiKey", Some("sk-alice-001")),
            ("Role", Some("admin")),
        ]),
    )
    .unwrap();
    eng.insert_raw(
        "User",
        fields(&[
            ("Email", Some("bob@example.com")),
            ("PasswordHash", Some("pw-bob")),
            ("ApiKey", Some("sk-bob-002")),
            ("Role", Some("member")),
        ]),
    )
    .unwrap();

    // 2. [Required] rejection leaves nothing behind
    assert!(eng
        .insert_raw("User", fields(&[("Email", None), ("Role", Some("guest"))]))
        .is_err());

    // 3. [UniqueKey] rejection on single insert & atomic batch rollback
    assert!(eng
        .insert_raw(
            "User",
            fields(&[("Email", Some("alice@example.com")), ("Role", Some("dup"))])
        )
        .is_err());

    assert!(eng
        .insert_batch_raw(
            "User",
            vec![
                fields(&[("Email", Some("carol@example.com")), ("Role", Some("member"))]),
                fields(&[("Email", Some("bob@example.com")), ("Role", Some("dup"))]),
            ]
        )
        .is_err());

    // 4. Incremental update + delta-log index update
    let updated = eng
        .update_raw(
            "User",
            "2",
            fields(&[("Role", Some("admin")), ("ApiKey", Some("sk-bob-rotated"))]),
        )
        .unwrap();
    assert!(updated);

    // 5. Reopen fresh from storage and verify EVERYTHING:
    //    - carol was rolled back from failed batch
    //    - PasswordHash verifies via VERIFY_HASH
    //    - ApiKey decrypts with application_key
    //    - XIDX2 delta log matches pages 100%
    let db = Database::open(
        eng.storage(),
        OpenOptions {
            password: None,
            application_key: Some("my-app-secret"),
            allow_locked_properties: false,
        },
    )
    .unwrap();
    assert_eq!(db.tables["App.User"].rows.len(), 2);
    assert_eq!(db.secrets, vec!["sk-alice-001", "sk-bob-rotated"]);

    let idx_report = db.verify_indexes(None);
    assert!(
        idx_report.is_ok(),
        "incremental delta index failed verification: {:?}",
        idx_report.problems
    );

    let vh = db
        .query(
            "SELECT Id, Email, ApiKey FROM \"User\" WHERE VERIFY_HASH(PasswordHash, 'pw-alice')",
            None,
        )
        .unwrap();
    assert_eq!(vh.rows.len(), 1);
    assert_eq!(vh.rows[0][0].to_json(), serde_json::json!(1));
    assert_eq!(vh.rows[0][2].to_json(), serde_json::json!("sk-alice-001"));

    let admins = db
        .query("SELECT Id FROM \"User\" WHERE Role = 'admin' ORDER BY Id", None)
        .unwrap();
    assert_eq!(admins.rows.len(), 2);
}

#[test]
fn cascade_deletes_children_and_self_referencing_tree() {
    let mem = MemoryStorage::new();
    let mut eng = XodEngine::open_or_create(mem, EngineOptions::default()).unwrap();

    // Parent -> Child -> Grandchild
    eng.register_table(TableSpec {
        table_name: "Shop.Customer".to_string(),
        entity_name: "Customer".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key().autonumber(),
            ColumnSpec::new("Name", ColumnType::Text).required(),
        ],
        cascades: vec![CascadeRule {
            child_table: "Shop.Order".to_string(),
            child_fk_column: "CustomerId".to_string(),
        }],
    })
    .unwrap();
    eng.register_table(TableSpec {
        table_name: "Shop.Order".to_string(),
        entity_name: "Order".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key().autonumber(),
            ColumnSpec::new("CustomerId", ColumnType::Int).indexed(),
        ],
        cascades: vec![CascadeRule {
            child_table: "Shop.Line".to_string(),
            child_fk_column: "OrderId".to_string(),
        }],
    })
    .unwrap();
    eng.register_table(TableSpec {
        table_name: "Shop.Line".to_string(),
        entity_name: "Line".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key().autonumber(),
            ColumnSpec::new("OrderId", ColumnType::Int).indexed(),
        ],
        cascades: vec![],
    })
    .unwrap();
    // Self-referencing tree (and cycle safe!)
    eng.register_table(TableSpec {
        table_name: "Org.Node".to_string(),
        entity_name: "Node".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key(),
            ColumnSpec::new("ParentId", ColumnType::Int).indexed(),
        ],
        cascades: vec![CascadeRule {
            child_table: "Org.Node".to_string(),
            child_fk_column: "ParentId".to_string(),
        }],
    })
    .unwrap();

    eng.insert_raw("Customer", fields(&[("Name", Some("Nadia"))])).unwrap();
    eng.insert_raw("Customer", fields(&[("Name", Some("Omar"))])).unwrap();
    eng.insert_raw("Order", fields(&[("CustomerId", Some("1"))])).unwrap();
    eng.insert_raw("Order", fields(&[("CustomerId", Some("2"))])).unwrap();
    eng.insert_raw("Line", fields(&[("OrderId", Some("1"))])).unwrap();
    eng.insert_raw("Line", fields(&[("OrderId", Some("1"))])).unwrap();
    eng.insert_raw("Line", fields(&[("OrderId", Some("2"))])).unwrap();

    // Deleting Customer 1 must cascade to Order 1 + Lines 1 & 2 (4 rows total)
    let deleted = eng.delete_raw("Customer", "1").unwrap();
    assert_eq!(deleted, 4);

    let db = Database::open(eng.storage(), OpenOptions::default()).unwrap();
    assert_eq!(db.tables["Shop.Customer"].rows.len(), 1);
    assert_eq!(db.tables["Shop.Order"].rows.len(), 1);
    assert_eq!(db.tables["Shop.Line"].rows.len(), 1);
    assert!(db.verify_indexes(None).is_ok());

    // Self-referencing tree with a cycle: 10 -> 11 -> 12 -> 10, plus unrelated 20
    eng.insert_raw("Node", fields(&[("Id", Some("10")), ("ParentId", Some("12"))])).unwrap();
    eng.insert_raw("Node", fields(&[("Id", Some("11")), ("ParentId", Some("10"))])).unwrap();
    eng.insert_raw("Node", fields(&[("Id", Some("12")), ("ParentId", Some("11"))])).unwrap();
    eng.insert_raw("Node", fields(&[("Id", Some("20")), ("ParentId", None)])).unwrap();

    let del_nodes = eng.delete_raw("Node", "10").unwrap();
    assert_eq!(del_nodes, 3);
    let db2 = Database::open(eng.storage(), OpenOptions::default()).unwrap();
    assert_eq!(db2.tables["Org.Node"].rows.len(), 1);
}

#[test]
fn explicit_transaction_rollback_and_buffered_flush() {
    let mem = MemoryStorage::new();
    let mut eng = XodEngine::open_or_create(
        mem,
        EngineOptions {
            durability: DurabilityMode::Buffered,
            ..Default::default()
        },
    )
    .unwrap();
    eng.register_table(TableSpec {
        table_name: "T.Note".to_string(),
        entity_name: "Note".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key().autonumber(),
            ColumnSpec::new("Text", ColumnType::Text),
        ],
        cascades: vec![],
    })
    .unwrap();
    eng.insert_raw("Note", fields(&[("Text", Some("committed"))])).unwrap();
    eng.flush().unwrap();

    eng.begin_transaction().unwrap();
    eng.insert_raw("Note", fields(&[("Text", Some("uncommitted"))])).unwrap();
    eng.rollback();

    let db = Database::open(eng.storage(), OpenOptions::default()).unwrap();
    assert_eq!(db.tables["T.Note"].rows.len(), 1);

    eng.begin_transaction().unwrap();
    eng.insert_raw("Note", fields(&[("Text", Some("tx-ok"))])).unwrap();
    eng.commit().unwrap();

    let db2 = Database::open(eng.storage(), OpenOptions::default()).unwrap();
    assert_eq!(db2.tables["T.Note"].rows.len(), 2);
}

/// Fault-injecting storage wrapper that fails after `fail_after_writes` writes, simulating
/// a power loss or crash mid-commit after `transaction.xwal` has been written!
#[derive(Clone)]
struct FaultyStorage {
    inner: MemoryStorage,
    fail_on_write_index: Option<usize>,
    write_count: usize,
}

impl StorageBackend for FaultyStorage {
    fn list_files(&self) -> Result<Vec<String>> {
        self.inner.list_files()
    }
    fn read_file(&self, name: &str) -> Result<Vec<u8>> {
        self.inner.read_file(name)
    }
    fn exists(&self, name: &str) -> bool {
        self.inner.exists(name)
    }
}

impl WritableStorage for FaultyStorage {
    fn write_file(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        self.write_count += 1;
        if self.fail_on_write_index == Some(self.write_count) {
            return Err(XodError::Storage {
                file: name.to_string(),
                message: "simulated crash mid-commit".to_string(),
            });
        }
        self.inner.write_file(name, bytes)
    }
    fn append_file(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        self.inner.append_file(name, bytes)
    }
    fn remove_file(&mut self, name: &str) -> Result<()> {
        self.inner.remove_file(name)
    }
}

#[test]
fn wal_crash_recovery_restores_exact_last_committed_state() {
    let faulty = FaultyStorage {
        inner: MemoryStorage::new(),
        fail_on_write_index: None,
        write_count: 0,
    };
    let mut eng = XodEngine::open_or_create(faulty, EngineOptions::default()).unwrap();
    eng.register_table(TableSpec {
        table_name: "Crash.Item".to_string(),
        entity_name: "Item".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key().autonumber(),
            ColumnSpec::new("Label", ColumnType::Text).indexed(),
        ],
        cascades: vec![],
    })
    .unwrap();
    eng.insert_raw("Item", fields(&[("Label", Some("v1"))])).unwrap();

    // Arm crash on the 2nd write of the next commit (right after transaction.xwal is written,
    // while writing the updated page / table!).
    eng.storage_mut().write_count = 0;
    eng.storage_mut().fail_on_write_index = Some(2);

    let err = eng.insert_raw("Item", fields(&[("Label", Some("v2-crashed"))]));
    assert!(err.is_err(), "simulated crash must fail commit");

    // Disable fault injector and verify storage was automatically rolled back cleanly.
    eng.storage_mut().fail_on_write_index = None;
    assert!(!eng.storage().exists("transaction.xwal"));

    let db = Database::open(eng.storage(), OpenOptions::default()).unwrap();
    assert_eq!(db.tables["Crash.Item"].rows.len(), 1);
    assert!(db.verify_indexes(None).is_ok());

    // Also test explicit offline recover_storage() when a crashed process leaves transaction.xwal on disk:
    let mut raw_mem = eng.storage().inner.clone();
    let orig_tab = raw_mem.read_file("Crash.Item.xtab").unwrap();
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    let wal_json = serde_json::json!({
        "version": 1,
        "kind": "xwal",
        "pre_images": {
            "Crash.Item.xtab": BASE64.encode(&orig_tab)
        },
        "created": ["orphan999.xpag"]
    });
    raw_mem
        .write_file("transaction.xwal", &serde_json::to_vec(&wal_json).unwrap())
        .unwrap();
    raw_mem
        .write_file("Crash.Item.xtab", b"CORRUPTED_PARTIAL_WRITE")
        .unwrap();
    raw_mem
        .write_file("orphan999.xpag", b"ORPHAN_PAGE")
        .unwrap();

    // Opening without recovery must refuse!
    assert!(Database::open(&raw_mem, OpenOptions::default()).is_err());

    // Running recover_storage restores exact pre-image and removes orphan!
    let rep = recover_storage(&mut raw_mem).unwrap();
    assert!(rep.recovered_wal);
    assert_eq!(rep.restored_files, 1);
    assert_eq!(rep.removed_orphans, 1);
    assert!(!raw_mem.exists("orphan999.xpag"));

    let recovered = Database::open(&raw_mem, OpenOptions::default()).unwrap();
    assert_eq!(recovered.tables["Crash.Item"].rows.len(), 1);
    assert!(recovered.verify_indexes(None).is_ok());
}

#[test]
fn compact_change_password_drop_lock_backup_and_read_mjs_interop() {
    let tmp = std::env::temp_dir().join("xod_rs_full_lifecycle_test");
    let _ = fs::remove_dir_all(&tmp);
    let db_dir = tmp.join("db");
    let backup_target = tmp.join("backup");

    // 1. Exclusive FsLock blocks second writer
    {
        let _lock1 = FsLock::acquire(&db_dir).unwrap();
        assert!(FsLock::acquire(&db_dir).is_err());
    }
    let _lock = FsLock::acquire(&db_dir).unwrap();

    let storage = FsStorage::new(&db_dir).with_sync(true);
    let mut eng = XodEngine::open_or_create(
        storage,
        EngineOptions {
            db_name: "life".to_string(),
            encoding: Encoding::Xml,
            page_size: 4,
            durability: DurabilityMode::Immediate,
            password: None,
            application_key: Some("app-k".to_string()),
            ..Default::default()
        },
    )
    .unwrap();

    eng.register_table(TableSpec {
        table_name: "Life.Rec".to_string(),
        entity_name: "Rec".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key().autonumber(),
            ColumnSpec::new("Tag", ColumnType::Text).indexed(),
            ColumnSpec::new("Secret", ColumnType::Text).crypto(CryptoSpec::Aes256),
        ],
        cascades: vec![],
    })
    .unwrap();
    eng.register_table(TableSpec {
        table_name: "Life.Temp".to_string(),
        entity_name: "Temp".to_string(),
        columns: vec![ColumnSpec::new("Id", ColumnType::Int).key().autonumber()],
        cascades: vec![],
    })
    .unwrap();

    for i in 1..=12 {
        eng.insert_raw(
            "Rec",
            fields(&[
                ("Tag", Some(if i % 2 == 0 { "even" } else { "odd" })),
                ("Secret", Some(&format!("sec-{i}"))),
            ]),
        )
        .unwrap();
    }
    eng.insert_raw("Temp", fields(&[])).unwrap();

    // Delete 8 rows, leaving 4 scattered across 3 pages; also drop Temp table.
    let del = eng
        .delete_where_raw("Rec", |el| {
            el.child("Id")
                .and_then(|c| c.text.as_deref())
                .and_then(|s| s.parse::<i64>().ok())
                .is_some_and(|id| id > 4)
        })
        .unwrap();
    assert_eq!(del, 8);
    assert!(eng.drop_table("Temp").unwrap());

    // Compact shrinks 3 pages down to 1 page and rebuilds clean XIDX2 v2!
    eng.compact().unwrap();
    let compacted_db = open_dir(
        &db_dir,
        OpenOptions {
            password: None,
            application_key: Some("app-k"),
            allow_locked_properties: false,
        },
    )
    .unwrap();
    assert_eq!(compacted_db.tables.len(), 1);
    assert_eq!(compacted_db.tables["Life.Rec"].pages, 1);
    assert_eq!(compacted_db.tables["Life.Rec"].rows.len(), 4);
    assert!(compacted_db.verify_indexes(None).is_ok());

    // Backup directory
    let backed = backup_dir(&db_dir, &backup_target).unwrap();
    assert!(backed >= 4);

    // Cross-engine read.mjs verification BEFORE encryption (proves compacted + delta-updated XIDX2 passes read.mjs!)
    let read_mjs = xod2_root().join("conformance/format/read.mjs");
    if read_mjs.is_file() {
        let script = format!(
            "import {{ readDatabase }} from 'file:///{}'; \
             const r = readDatabase('{}', null, {{ 'Life.Rec': {{ Id: 'int', Tag: 'text' }} }}, 'app-k'); \
             if (r.indexProblems.length) {{ console.error(r.indexProblems); process.exit(1); }} \
             if (r.content['Life.Rec'].length !== 4) {{ console.error('row count mismatch'); process.exit(1); }} \
             if (r.secrets.length !== 4) {{ console.error('secrets mismatch', r.secrets); process.exit(1); }} \
             console.log('ok', r.secrets.join(','));",
            read_mjs.display().to_string().replace('\\', "/"),
            db_dir.display().to_string().replace('\\', "/"),
        );
        let out = Command::new("node")
            .args(["--input-type=module", "-e", &script])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "read.mjs failed on compacted xod-rs db:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Rotate password: None -> "pw-one" -> "pw-two" -> None
    eng.change_password(Some("pw-one".to_string())).unwrap();
    assert!(open_dir(&db_dir, OpenOptions::default()).is_err());
    let pw1 = open_dir(
        &db_dir,
        OpenOptions {
            password: Some("pw-one"),
            application_key: None,
            allow_locked_properties: false,
        },
    )
    .unwrap();
    assert_eq!(pw1.secrets, vec!["sec-1", "sec-2", "sec-3", "sec-4"]);

    eng.change_password(Some("pw-two".to_string())).unwrap();
    assert!(open_dir(
        &db_dir,
        OpenOptions {
            password: Some("pw-one"),
            ..Default::default()
        }
    )
    .is_err());

    // Verify independent read.mjs opens our password-rotated database too!
    if read_mjs.is_file() {
        let script = format!(
            "import {{ readDatabase }} from 'file:///{}'; \
             const r = readDatabase('{}', 'pw-two', {{ 'Life.Rec': {{ Id: 'int', Tag: 'text' }} }}); \
             if (r.indexProblems.length) {{ console.error(r.indexProblems); process.exit(1); }} \
             if (r.secrets.length !== 4) {{ console.error('secrets mismatch'); process.exit(1); }}",
            read_mjs.display().to_string().replace('\\', "/"),
            db_dir.display().to_string().replace('\\', "/"),
        );
        let out = Command::new("node")
            .args(["--input-type=module", "-e", &script])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "read.mjs failed on password-encrypted xod-rs db:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    eng.change_password(None).unwrap();
    let plain_again = open_dir(
        &db_dir,
        OpenOptions {
            password: None,
            application_key: Some("app-k"),
            allow_locked_properties: false,
        },
    )
    .unwrap();
    assert_eq!(plain_again.secrets, vec!["sec-1", "sec-2", "sec-3", "sec-4"]);

    drop(_lock);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn xod_context_high_level_api_and_exclusive_lock() {
    use xod_core::define_xod_entity;
    use xod_fs::XodContext;

    define_xod_entity!(
        #[derive(Debug, PartialEq)]
        struct Customer => "Shop.Customer" {
            id: i64 => "Id" [key, autonumber],
            email: String => "Email" [required, unique],
            name: String => "Name" [required],
            country: String => "Country" [indexed],
        }
    );

    let tmp = std::env::temp_dir().join("xod_rs_context_api_test");
    let _ = fs::remove_dir_all(&tmp);
    let db_path = tmp.join("shop.xod");

    {
        let mut db = XodContext::open(&db_path).unwrap();

        // Exclusive lock prevents a second open while db is alive.
        assert!(XodContext::open(&db_path).is_err());

        db.insert(&Customer {
            id: 0,
            email: "nadia@example.com".into(),
            name: "Nadia".into(),
            country: "SA".into(),
        })
        .unwrap();
        db.insert_range(&[
            Customer {
                id: 0,
                email: "omar@example.com".into(),
                name: "Omar".into(),
                country: "AE".into(),
            },
            Customer {
                id: 0,
                email: "sara@example.com".into(),
                name: "Sara".into(),
                country: "SA".into(),
            },
        ])
        .unwrap();

        assert_eq!(db.count::<Customer>(), 3);
        let sa = db.query::<Customer, _>(|c| c.country == "SA").unwrap();
        assert_eq!(sa.len(), 2);

        let mut nadia = db
            .find::<Customer, _>(|c| c.email == "nadia@example.com")
            .unwrap()
            .unwrap();
        nadia.name = "Nadia K.".into();
        assert!(db.update(&nadia).unwrap());

        let sql_res = db
            .sql("SELECT Name FROM \"Shop.Customer\" WHERE Id = 1")
            .unwrap()
            .unwrap();
        assert_eq!(sql_res.rows[0][0].to_json(), serde_json::json!("Nadia K."));

        assert_eq!(db.delete(&sa[1]).unwrap(), 1);
        assert_eq!(db.count::<Customer>(), 2);
    }

    // Lock released on Drop: re-opening cleanly reads persisted rows.
    let db2 = XodContext::open(&db_path).unwrap();
    let rows: Vec<Customer> = db2.select().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].name, "Nadia K.");
    drop(db2);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn default_entropy_uses_csprng_and_seed_opt_in_is_deterministic() {
    use xod_core::MemoryStorage;

    let make_secret_db = |seed: Option<u64>| -> Vec<u8> {
        let mut eng = XodEngine::open_or_create(
            MemoryStorage::new(),
            EngineOptions {
                db_name: "sec".to_string(),
                encoding: Encoding::Xml,
                application_key: Some("app-k".to_string()),
                entropy_seed: seed,
                ..Default::default()
            },
        )
        .unwrap();
        eng.register_table(TableSpec {
            table_name: "Sec.Vault".to_string(),
            entity_name: "Vault".to_string(),
            columns: vec![
                ColumnSpec::new("Id", ColumnType::Int).key().autonumber(),
                ColumnSpec::new("Secret", ColumnType::Text).crypto(CryptoSpec::Aes256),
            ],
            cascades: vec![],
        })
        .unwrap();
        eng.insert_raw("Vault", fields(&[("Secret", Some("top-secret"))]))
            .unwrap();
        eng.storage().read_file("sec.xod").unwrap()
    };

    // Default (None): OS CSPRNG produces distinct keys/salts/nonces across instances.
    let root_a = make_secret_db(None);
    let root_b = make_secret_db(None);
    assert_ne!(root_a, root_b, "CSPRNG default must not emit identical PropertyKey wraps");

    // Explicit seed: reproducible for deterministic tests.
    let det_a = make_secret_db(Some(42));
    let det_b = make_secret_db(Some(42));
    assert_eq!(det_a, det_b);
}

#[test]
fn change_password_none_refused_without_application_key_when_aes256_exists() {
    let tmp = std::env::temp_dir().join("xod_rs_refuse_loose_aes256_test");
    let _ = fs::remove_dir_all(&tmp);

    let mut eng = XodEngine::open_or_create(
        FsStorage::new(&tmp).with_sync(true),
        EngineOptions {
            db_name: "vault".to_string(),
            encoding: Encoding::Xml,
            password: Some("strong-pw".to_string()),
            application_key: None,
            ..Default::default()
        },
    )
    .unwrap();
    eng.register_table(TableSpec {
        table_name: "Sec.Item".to_string(),
        entity_name: "Item".to_string(),
        columns: vec![
            ColumnSpec::new("Id", ColumnType::Int).key().autonumber(),
            ColumnSpec::new("Token", ColumnType::Text).crypto(CryptoSpec::Aes256),
        ],
        cascades: vec![],
    })
    .unwrap();
    eng.insert_raw("Item", fields(&[("Token", Some("secret-token"))]))
        .unwrap();

    // Removing password without application_key must be refused cleanly, leaving no .xpwlog.
    let err = eng.change_password(None).unwrap_err();
    assert!(
        matches!(err, xod_core::XodError::Crypto(_)),
        "expected Crypto error, got {err:?}"
    );
    assert!(
        !tmp.join("password.xpwlog").exists(),
        "refused change_password must not leave a password.xpwlog journal"
    );

    // Database remains intact under original password.
    let db = open_dir(
        &tmp,
        OpenOptions {
            password: Some("strong-pw"),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(db.secrets, vec!["secret-token"]);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn fs_lock_acquires_over_stale_lock_file_from_dead_process() {
    let tmp = std::env::temp_dir().join("xod_rs_stale_lock_test");
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    // Simulate a crashed process that left xod.lock behind on disk.
    let lock_file = tmp.join("xod.lock");
    fs::write(&lock_file, "pid=999999\n").unwrap();

    {
        let _lock = FsLock::acquire(&tmp).expect("must acquire over unlocked stale xod.lock");
        assert!(
            FsLock::acquire(&tmp).is_err(),
            "second concurrent acquire must fail while lock is held"
        );
    }

    // Re-acquiring after drop succeeds cleanly.
    let _lock2 = FsLock::acquire(&tmp).expect("must re-acquire after previous lock dropped");
    drop(_lock2);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn fs_recover_storage_cleans_db_tmp_orphans_and_preserves_user_tmp_files() {
    let tmp = std::env::temp_dir().join("xod_rs_orphan_tmp_recovery_test");
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    // Create a valid database on disk
    {
        let mut eng = XodEngine::open_or_create(
            FsStorage::new(&tmp).with_sync(true),
            EngineOptions {
                db_name: "app".to_string(),
                encoding: Encoding::Xml,
                ..Default::default()
            },
        )
        .unwrap();
        eng.register_table(TableSpec {
            table_name: "App.Note".to_string(),
            entity_name: "Note".to_string(),
            columns: vec![
                ColumnSpec::new("Id", ColumnType::Int).key().autonumber(),
                ColumnSpec::new("Title", ColumnType::Text).required(),
            ],
            cascades: vec![],
        })
        .unwrap();
        eng.insert_raw("Note", fields(&[("Title", Some("hello"))]))
            .unwrap();
    }

    // Drop leftover atomic-write database `.tmp` files and unrelated user `.tmp` files
    let db_orphans = [
        "app.xod.tmp",
        "App.Note.xtab.tmp",
        "p00010001.xpag.tmp",
        "App.Note.xidx.tmp",
        "transaction.xwal.tmp",
        "password.xpwlog.tmp",
    ];
    for f in db_orphans {
        fs::write(tmp.join(f), b"partial atomic write").unwrap();
    }
    fs::write(tmp.join("notes.txt.tmp"), b"keep user draft").unwrap();

    let mut storage = FsStorage::new(&tmp).with_sync(true);
    let report = recover_storage(&mut storage).unwrap();
    assert_eq!(report.removed_orphans, db_orphans.len());

    for f in db_orphans {
        assert!(!tmp.join(f).exists(), "orphan '{f}' should have been removed");
    }
    assert!(tmp.join("notes.txt.tmp").exists(), "notes.txt.tmp must be preserved");
    assert_eq!(fs::read(tmp.join("notes.txt.tmp")).unwrap(), b"keep user draft");

    // Database still opens and verifies cleanly
    let db = open_dir(&tmp, OpenOptions::default()).unwrap();
    assert_eq!(db.tables["App.Note"].rows.len(), 1);
    assert!(db.verify_indexes(None).is_ok());

    let _ = fs::remove_dir_all(&tmp);
}
