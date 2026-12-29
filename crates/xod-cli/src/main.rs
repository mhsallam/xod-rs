mod bench;
mod xodbench;

use std::env;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use xod_core::sql::SqlResult;
use xod_core::{
    recover_storage, write_database, Encoding, EngineOptions, OpenOptions, WriteOptions, XodEngine,
};
use xod_fs::{backup_dir, open_path, pack_dir_to_xodx, unpack_xodx_to_dir, FsLock, FsStorage};

fn usage() {
    eprintln!("xod {} — inspect, query, convert, encrypt, maintain, and pack XOD databases", env!("CARGO_PKG_VERSION"));
    eprintln!();
    eprintln!("Usage:");
    eprintln!("  xod stats           <path|file.xodx> [password opts] [--app-key <key>]");
    eprintln!("  xod verify          <path|file.xodx> [password opts] [--app-key <key>]");
    eprintln!("  xod dump            <path|file.xodx> [password opts] [--app-key <key>]");
    eprintln!("  xod query           <path|file.xodx> <sql> [--format table|json|csv] [--param k=v ...] [--pos v ...] [password opts] [--app-key <key>]");
    eprintln!("  xod convert         <src> <dst-dir> --format xml|json|binary [password opts] [--app-key <key>]");
    eprintln!("  xod secure          <path> [password opts]");
    eprintln!("  xod loose           <path> [password opts]");
    eprintln!("  xod change-password <path> [--old <pw>] [--new <pw>] [--app-key <key>]");
    eprintln!("  xod compact         <path> [password opts] [--app-key <key>]");
    eprintln!("  xod recover         <path>");
    eprintln!("  xod backup          <src-dir> <dst-dir>");
    eprintln!("  xod pack            <src-dir> <out.xodx>");
    eprintln!("  xod unpack          <in.xodx> <out-dir>");
    eprintln!("  xod bench           [--rows <n>]");
    eprintln!("  xod xodbench        [--iterations <n>] [--suite flat|relational|concurrency] [--smoke] [--out <file.json>]");
    eprintln!();
    eprintln!("Password options:");
    eprintln!("  --password <value>       Pass password directly");
    eprintln!("  --password-env <NAME>    Read password from an environment variable");
    eprintln!("  --password-stdin         Read password from standard input");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueryFormat {
    Table,
    Json,
    Csv,
}

/// Resolves a database directory from either a folder path or a root file path (`app.xod`, `.xodj`, `.xodb`).
/// Returns `None` for `.xodx` archive files (which are opened read-only without a directory lock).
fn resolve_db_dir(path: &Path) -> Option<PathBuf> {
    let lower = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if lower == "xodx" {
        return None;
    }
    if path.is_file() && matches!(lower.as_str(), "xod" | "xodj" | "xodb") {
        return Some(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf(),
        );
    }
    Some(path.to_path_buf())
}

fn read_password_from_env(var_name: &str) -> Result<String, String> {
    env::var(var_name).map_err(|_| format!("environment variable '{var_name}' is not set"))
}

fn read_password_from_stdin() -> Result<String, String> {
    let mut buf = String::new();
    io::stdin()
        .read_to_string(&mut buf)
        .map_err(|e| format!("failed reading password from stdin: {e}"))?;
    let trimmed = buf
        .strip_prefix('\u{feff}')
        .unwrap_or(&buf)
        .trim_end_matches(&['\r', '\n'][..]);
    Ok(trimmed.to_string())
}

fn check_single_password_source(already_set: bool) -> Result<(), &'static str> {
    if already_set {
        Err("specify only one of --password, --password-env, or --password-stdin")
    } else {
        Ok(())
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        usage();
        return ExitCode::from(2);
    }

    let cmd = args[0].as_str();

    if matches!(cmd, "-h" | "--help" | "help") {
        usage();
        return ExitCode::SUCCESS;
    }

    if matches!(cmd, "-V" | "--version" | "version") {
        println!("xod {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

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
        let dir = resolve_db_dir(Path::new(&args[1])).unwrap_or_else(|| PathBuf::from(&args[1]));
        let _lock = match FsLock::acquire(&dir) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
        };
        let mut storage = FsStorage::new(&dir).with_sync(true);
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
        let src = resolve_db_dir(Path::new(&args[1])).unwrap_or_else(|| PathBuf::from(&args[1]));
        let _lock = match FsLock::acquire(&src) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
        };
        return match backup_dir(&src, &args[2]) {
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

    if matches!(cmd, "compact" | "change-password" | "secure" | "loose") {
        let dir = resolve_db_dir(Path::new(&args[1])).unwrap_or_else(|| PathBuf::from(&args[1]));
        let mut pw: Option<String> = None;
        let mut new_pw: Option<String> = None;
        let mut app_key: Option<String> = None;
        let mut j = 2;
        while j < args.len() {
            match args[j].as_str() {
                "--password" | "--old" => {
                    if let Err(e) = check_single_password_source(pw.is_some()) {
                        eprintln!("error: {e}");
                        return ExitCode::from(2);
                    }
                    if j + 1 >= args.len() {
                        eprintln!("error: {} requires a value", args[j]);
                        return ExitCode::from(2);
                    }
                    pw = Some(args[j + 1].clone());
                    j += 2;
                }
                "--password-env" => {
                    if let Err(e) = check_single_password_source(pw.is_some()) {
                        eprintln!("error: {e}");
                        return ExitCode::from(2);
                    }
                    if j + 1 >= args.len() {
                        eprintln!("error: --password-env requires a variable name");
                        return ExitCode::from(2);
                    }
                    match read_password_from_env(&args[j + 1]) {
                        Ok(v) => pw = Some(v),
                        Err(e) => {
                            eprintln!("error: {e}");
                            return ExitCode::from(2);
                        }
                    }
                    j += 2;
                }
                "--password-stdin" => {
                    if let Err(e) = check_single_password_source(pw.is_some()) {
                        eprintln!("error: {e}");
                        return ExitCode::from(2);
                    }
                    match read_password_from_stdin() {
                        Ok(v) => pw = Some(v),
                        Err(e) => {
                            eprintln!("error: {e}");
                            return ExitCode::from(2);
                        }
                    }
                    j += 1;
                }
                "--new" => {
                    if j + 1 >= args.len() {
                        eprintln!("error: --new requires a value");
                        return ExitCode::from(2);
                    }
                    new_pw = Some(args[j + 1].clone());
                    j += 2;
                }
                "--app-key" => {
                    if j + 1 >= args.len() {
                        eprintln!("error: --app-key requires a value");
                        return ExitCode::from(2);
                    }
                    app_key = Some(args[j + 1].clone());
                    j += 2;
                }
                other => {
                    eprintln!("error: unknown option '{other}'");
                    return ExitCode::from(2);
                }
            }
        }

        if cmd == "secure" && pw.is_some() && new_pw.is_some() {
            eprintln!("error: specify only one password option for secure");
            return ExitCode::from(2);
        }
        if cmd == "secure" && pw.as_deref().unwrap_or("").is_empty() && new_pw.as_deref().unwrap_or("").is_empty() {
            eprintln!("error: secure requires --password, --password-env, or --password-stdin");
            return ExitCode::from(2);
        }
        if cmd == "loose" && pw.as_deref().unwrap_or("").is_empty() {
            eprintln!("error: loose requires --password, --password-env, or --password-stdin");
            return ExitCode::from(2);
        }

        let _lock = match FsLock::acquire(&dir) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
        };
        let storage = FsStorage::new(&dir).with_sync(true);
        let open_pw = if cmd == "secure" { None } else { pw.clone() };
        let mut eng = match XodEngine::open_or_create(
            storage,
            EngineOptions {
                password: open_pw,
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
        let res = match cmd {
            "compact" => eng.compact(),
            "secure" => eng.change_password(new_pw.or(pw)),
            "loose" => eng.change_password(None),
            _ => eng.change_password(new_pw),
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
        let src = resolve_db_dir(Path::new(&args[1])).unwrap_or_else(|| PathBuf::from(&args[1]));
        let _lock = match FsLock::acquire(&src) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
        };
        return match pack_dir_to_xodx(&src, &args[2]) {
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

    let raw_target = PathBuf::from(&args[1]);
    let db_dir = resolve_db_dir(&raw_target);
    let target = db_dir.clone().unwrap_or(raw_target);

    let mut sql_arg: Option<String> = None;
    let mut dst_dir: Option<PathBuf> = None;
    let mut convert_format = Encoding::Json;
    let mut query_format = QueryFormat::Table;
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
                if let Err(e) = check_single_password_source(password.is_some()) {
                    eprintln!("error: {e}");
                    return ExitCode::from(2);
                }
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --password requires a value");
                    return ExitCode::from(2);
                }
                password = Some(args[i].clone());
            }
            "--password-env" => {
                if let Err(e) = check_single_password_source(password.is_some()) {
                    eprintln!("error: {e}");
                    return ExitCode::from(2);
                }
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --password-env requires a variable name");
                    return ExitCode::from(2);
                }
                match read_password_from_env(&args[i]) {
                    Ok(v) => password = Some(v),
                    Err(e) => {
                        eprintln!("error: {e}");
                        return ExitCode::from(2);
                    }
                }
            }
            "--password-stdin" => {
                if let Err(e) = check_single_password_source(password.is_some()) {
                    eprintln!("error: {e}");
                    return ExitCode::from(2);
                }
                match read_password_from_stdin() {
                    Ok(v) => password = Some(v),
                    Err(e) => {
                        eprintln!("error: {e}");
                        return ExitCode::from(2);
                    }
                }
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
                    eprintln!("error: --format requires a value");
                    return ExitCode::from(2);
                }
                if cmd == "query" {
                    query_format = match args[i].to_ascii_lowercase().as_str() {
                        "table" => QueryFormat::Table,
                        "json" => QueryFormat::Json,
                        "csv" => QueryFormat::Csv,
                        other => {
                            eprintln!("error: unknown query format '{other}' (expected table, json, or csv)");
                            return ExitCode::from(2);
                        }
                    };
                } else {
                    convert_format = match args[i].to_ascii_lowercase().as_str() {
                        "xml" => Encoding::Xml,
                        "json" => Encoding::Json,
                        "binary" => Encoding::Binary,
                        other => {
                            eprintln!("error: unknown format '{other}' (expected xml, json, or binary)");
                            return ExitCode::from(2);
                        }
                    };
                }
            }
            other => {
                eprintln!("error: unknown option '{other}'");
                usage();
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let _lock = if let Some(ref dir) = db_dir {
        if dir.is_dir() {
            match FsLock::acquire(dir) {
                Ok(l) => Some(l),
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
            }
        } else {
            None
        }
    } else {
        None
    };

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
                    match query_format {
                        QueryFormat::Table => print!("{}", format_table(&res)),
                        QueryFormat::Json => {
                            println!("{}", serde_json::to_string_pretty(&res.to_json()).unwrap());
                        }
                        QueryFormat::Csv => print!("{}", format_csv(&res)),
                    }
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
                encoding: convert_format,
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

fn cell_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn format_table(res: &SqlResult) -> String {
    let json = res.to_json();
    let cols: Vec<String> = json["columns"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|c| c["name"].as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default();
    let rows: Vec<Vec<String>> = json["rows"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|r| {
                    r.as_array()
                        .map(|cells| cells.iter().map(cell_text).collect())
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default();

    if cols.is_empty() {
        return String::new();
    }

    let mut widths: Vec<usize> = cols.iter().map(|c| c.chars().count()).collect();
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
    }

    let mut out = String::new();
    for (i, col) in cols.iter().enumerate() {
        if i > 0 {
            out.push_str(" | ");
        }
        let pad = widths[i].saturating_sub(col.chars().count());
        out.push_str(col);
        for _ in 0..pad {
            out.push(' ');
        }
    }
    out.push('\n');

    for (i, &w) in widths.iter().enumerate() {
        if i > 0 {
            out.push_str("-+-");
        }
        for _ in 0..w {
            out.push('-');
        }
    }
    out.push('\n');

    for row in &rows {
        for (i, w) in widths.iter().enumerate() {
            if i > 0 {
                out.push_str(" | ");
            }
            let val = row.get(i).map(|s| s.as_str()).unwrap_or("");
            let pad = w.saturating_sub(val.chars().count());
            out.push_str(val);
            for _ in 0..pad {
                out.push(' ');
            }
        }
        out.push('\n');
    }
    out
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn format_csv(res: &SqlResult) -> String {
    let json = res.to_json();
    let mut out = String::new();
    if let Some(cols) = json["columns"].as_array() {
        let line: Vec<String> = cols
            .iter()
            .map(|c| csv_escape(c["name"].as_str().unwrap_or("")))
            .collect();
        out.push_str(&line.join(","));
        out.push('\n');
    }
    if let Some(rows) = json["rows"].as_array() {
        for r in rows {
            if let Some(cells) = r.as_array() {
                let line: Vec<String> = cells.iter().map(|v| csv_escape(&cell_text(v))).collect();
                out.push_str(&line.join(","));
                out.push('\n');
            }
        }
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;
    use xod_core::sql::types::{SqlType, SqlValue};
    use xod_core::sql::SqlColumn;

    #[test]
    fn formats_table_and_csv_cleanly() {
        let res = SqlResult {
            columns: vec![
                SqlColumn {
                    name: "Category".to_string(),
                    sql_type: SqlType::Text,
                },
                SqlColumn {
                    name: "n".to_string(),
                    sql_type: SqlType::Integer,
                },
            ],
            rows: vec![
                vec![SqlValue::Text("garden".to_string()), SqlValue::Integer(3)],
                vec![
                    SqlValue::Text("home, kitchen".to_string()),
                    SqlValue::Integer(4),
                ],
            ],
            warnings: Vec::new(),
        };

        let table = format_table(&res);
        assert!(table.contains("Category      | n"));
        assert!(table.contains("--------------+-"));
        assert!(table.contains("garden        | 3"));

        let csv = format_csv(&res);
        assert_eq!(csv, "Category,n\ngarden,3\n\"home, kitchen\",4\n");
    }

    #[test]
    fn resolves_xodx_as_none_and_dir_as_some() {
        assert!(resolve_db_dir(Path::new("shop.xodx")).is_none());
        assert_eq!(
            resolve_db_dir(Path::new("data/app")),
            Some(PathBuf::from("data/app"))
        );
    }
}
