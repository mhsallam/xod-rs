mod bench;
mod xodbench;

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use xod_core::{
    recover_storage, write_database, Encoding, EngineOptions, OpenOptions, WriteOptions, XodEngine,
};
use xod_fs::{backup_dir, open_path, pack_dir_to_xodx, unpack_xodx_to_dir, FsLock, FsStorage};

fn usage() {
    eprintln!("xod-rs — inspect, verify, query, convert, maintain, and pack XOD databases");
    eprintln!();
    eprintln!("Usage:");
    eprintln!("  xod-rs stats           <dir|file.xodx> [--password <pw>] [--app-key <key>]");
    eprintln!("  xod-rs verify          <dir|file.xodx> [--password <pw>] [--app-key <key>]");
    eprintln!("  xod-rs dump            <dir|file.xodx> [--password <pw>] [--app-key <key>]");
    eprintln!("  xod-rs query           <dir|file.xodx> <sql> [--param k=v ...] [--pos v ...] [--password <pw>] [--app-key <key>]");
    eprintln!("  xod-rs convert         <src> <dst-dir> --format xml|json|binary [--password <pw>] [--app-key <key>]");
    eprintln!("  xod-rs recover         <dir>");
    eprintln!("  xod-rs compact         <dir> [--password <pw>] [--app-key <key>]");
    eprintln!("  xod-rs change-password <dir> [--old <pw>] [--new <pw>]");
    eprintln!("  xod-rs backup          <src-dir> <dst-dir>");
    eprintln!("  xod-rs pack            <dir> <out.xodx>");
    eprintln!("  xod-rs unpack          <in.xodx> <out-dir>");
    eprintln!("  xod-rs bench           [--rows <n>]");
    eprintln!("  xod-rs xodbench        [--iterations <n>] [--suite flat|relational|concurrency] [--smoke] [--out <file.json>]");
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        usage();
        return ExitCode::from(2);
    }

    let cmd = args[0].as_str();

    if cmd == "xodbench-worker" {
        if args.len() != 5 {
            eprintln!("error: xodbench-worker expects <engine> <suite> <scale> <iter>");
            return ExitCode::from(2);
        }
        let iter: usize = args[4].parse().unwrap_or(1);
        let run = xodbench::run_worker(&args[1], &args[2], &args[3], iter);
        println!("{}", serde_json::to_string(&run).unwrap());
        return ExitCode::SUCCESS;
    }

    if cmd == "xodbench" {
        let mut iterations = 3usize;
        let mut smoke = false;
        let mut only_suite: Option<String> = None;
        let mut out_path: Option<PathBuf> = None;
        let mut j = 1;
        while j < args.len() {
            match args[j].as_str() {
                "--iterations" if j + 1 < args.len() => {
                    iterations = match args[j + 1].parse() {
                        Ok(n) if n > 0 => n,
                        _ => {
                            eprintln!("error: --iterations must be a positive integer");
                            return ExitCode::from(2);
                        }
                    };
                    j += 2;
                }
                "--smoke" => {
                    smoke = true;
                    j += 1;
                }
                "--suite" if j + 1 < args.len() => {
                    only_suite = Some(args[j + 1].clone());
                    j += 2;
                }
                "--out" if j + 1 < args.len() => {
                    out_path = Some(PathBuf::from(&args[j + 1]));
                    j += 2;
                }
                other => {
                    eprintln!("error: unknown xodbench option '{other}'");
                    return ExitCode::from(2);
                }
            }
        }
        return match xodbench::run_orchestrator(
            iterations,
            smoke,
            only_suite.as_deref(),
            out_path.as_deref(),
        ) {
            Ok(results) => {
                if out_path.is_none() {
                    println!("{}", serde_json::to_string_pretty(&results).unwrap());
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    if cmd == "bench" {
        let mut rows = 10_000usize;
        if args.len() == 3 && args[1] == "--rows" {
            rows = match args[2].parse() {
                Ok(n) if n > 0 => n,
                _ => {
                    eprintln!("error: --rows must be a positive integer");
                    return ExitCode::from(2);
                }
            };
        } else if args.len() != 1 {
            usage();
            return ExitCode::from(2);
        }
        let results = bench::run_bench(rows);
        println!("{}", serde_json::to_string_pretty(&results).unwrap());
        return ExitCode::SUCCESS;
    }

    if args.len() < 2 {
        usage();
        return ExitCode::from(2);
    }

    if cmd == "recover" {
        let mut storage = FsStorage::new(&args[1]).with_sync(true);
        return match recover_storage(&mut storage) {
            Ok(rep) => {
                println!("{}", serde_json::to_string_pretty(&rep).unwrap());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    if cmd == "backup" {
        if args.len() != 3 {
            usage();
            return ExitCode::from(2);
        }
        return match backup_dir(&args[1], &args[2]) {
            Ok(n) => {
                println!("backed up {n} files to {}", args[2]);
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    if cmd == "compact" || cmd == "change-password" {
        let dir = PathBuf::from(&args[1]);
        let mut old_pw: Option<String> = None;
        let mut new_pw: Option<String> = None;
        let mut app_key: Option<String> = None;
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--password" | "--old" if j + 1 < args.len() => {
                    old_pw = Some(args[j + 1].clone());
                    j += 2;
                }
                "--new" if j + 1 < args.len() => {
                    new_pw = Some(args[j + 1].clone());
                    j += 2;
                }
                "--app-key" if j + 1 < args.len() => {
                    app_key = Some(args[j + 1].clone());
                    j += 2;
                }
                other => {
                    eprintln!("error: unknown option '{other}'");
                    return ExitCode::from(2);
                }
            }
        }
        let _lock = match FsLock::acquire(&dir) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
        };
        let storage = FsStorage::new(&dir).with_sync(true);
        let mut eng = match XodEngine::open_or_create(
            storage,
            EngineOptions {
                password: old_pw,
                application_key: app_key,
                ..Default::default()
            },
        ) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
        };
        let res = if cmd == "compact" {
            eng.compact()
        } else {
            eng.change_password(new_pw)
        };
        return match res {
            Ok(()) => {
                println!("{cmd} ok");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    if cmd == "pack" {
        if args.len() != 3 {
            usage();
            return ExitCode::from(2);
        }
        return match pack_dir_to_xodx(&args[1], &args[2]) {
            Ok(bytes) => {
                println!("packed {} ({bytes} bytes)", args[2]);
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    if cmd == "unpack" {
        if args.len() != 3 {
            usage();
            return ExitCode::from(2);
        }
        return match unpack_xodx_to_dir(&args[1], &args[2]) {
            Ok(count) => {
                println!("unpacked {count} files to {}", args[2]);
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    let target = PathBuf::from(&args[1]);
    let mut sql_arg: Option<String> = None;
    let mut dst_dir: Option<PathBuf> = None;
    let mut format = Encoding::Xml;
    let mut password: Option<String> = None;
    let mut app_key: Option<String> = None;
    let mut sql_params = xod_core::sql::SqlParams::new();

    let mut i = 2;
    if cmd == "query" {
        if i >= args.len() {
            eprintln!("error: query requires a SQL string");
            usage();
            return ExitCode::from(2);
        }
        sql_arg = Some(args[i].clone());
        i += 1;
    } else if cmd == "convert" {
        if i >= args.len() {
            eprintln!("error: convert requires a destination directory");
            usage();
            return ExitCode::from(2);
        }
        dst_dir = Some(PathBuf::from(&args[i]));
        i += 1;
    }

    while i < args.len() {
        match args[i].as_str() {
            "--password" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --password requires a value");
                    return ExitCode::from(2);
                }
                password = Some(args[i].clone());
            }
            "--app-key" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --app-key requires a value");
                    return ExitCode::from(2);
                }
                app_key = Some(args[i].clone());
            }
            "--param" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --param requires key=value");
                    return ExitCode::from(2);
                }
                let Some((k, v)) = args[i].split_once('=') else {
                    eprintln!("error: --param expects key=value");
                    return ExitCode::from(2);
                };
                sql_params.named.insert(k.to_string(), parse_cli_param(v));
            }
            "--pos" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --pos requires a value");
                    return ExitCode::from(2);
                }
                sql_params.positional.push(parse_cli_param(&args[i]));
            }
            "--format" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --format requires xml, json, or binary");
                    return ExitCode::from(2);
                }
                format = match args[i].to_ascii_lowercase().as_str() {
                    "xml" => Encoding::Xml,
                    "json" => Encoding::Json,
                    "binary" => Encoding::Binary,
                    other => {
                        eprintln!("error: unknown format '{other}'");
                        return ExitCode::from(2);
                    }
                };
            }
            other => {
                eprintln!("error: unknown option '{other}'");
                usage();
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let db = match open_path(
        &target,
        OpenOptions {
            password: password.as_deref(),
            application_key: app_key.as_deref(),
            allow_locked_properties: cmd == "query",
        },
    ) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    match cmd {
        "stats" => {
            let stats = db.stats();
            println!("{}", serde_json::to_string_pretty(&stats).unwrap());
            ExitCode::SUCCESS
        }
        "verify" => {
            let report = db.verify_indexes(None);
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            if report.is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        "dump" => {
            let content = db.to_conformance_json(None);
            println!("{}", serde_json::to_string_pretty(&content).unwrap());
            ExitCode::SUCCESS
        }
        "query" => {
            let sql = sql_arg.as_deref().unwrap();
            let opts = xod_core::sql::QueryOptions {
                params: sql_params,
                ..Default::default()
            };
            match db.query_with_options(sql, opts) {
                Ok(res) => {
                    println!("{}", serde_json::to_string_pretty(&res.to_json()).unwrap());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "convert" => {
            let mut out = FsStorage::new(dst_dir.unwrap());
            let opts = WriteOptions {
                encoding: format,
                ..WriteOptions::default()
            };
            match write_database(&db, &mut out, &opts, None) {
                Ok(stats) => {
                    println!("{}", serde_json::to_string_pretty(&stats).unwrap());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        other => {
            eprintln!("error: unknown command '{other}'");
            usage();
            ExitCode::from(2)
        }
    }
}

fn parse_cli_param(s: &str) -> xod_core::sql::types::SqlValue {
    if s.eq_ignore_ascii_case("null") {
        xod_core::sql::types::SqlValue::Null
    } else if s.eq_ignore_ascii_case("true") {
        xod_core::sql::types::SqlValue::Bool(true)
    } else if s.eq_ignore_ascii_case("false") {
        xod_core::sql::types::SqlValue::Bool(false)
    } else if let Ok(i) = s.parse::<i64>() {
        xod_core::sql::types::SqlValue::Integer(i)
    } else if let Ok(d) = s.parse::<f64>() {
        xod_core::sql::types::SqlValue::Double(d)
    } else {
        xod_core::sql::types::SqlValue::Text(s.to_string())
    }
}
