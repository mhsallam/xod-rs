use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use xod_core::OpenOptions;
use xod_fs::open_dir;

fn usage() {
    eprintln!("xod-rs — inspect, verify, and query XOD databases");
    eprintln!();
    eprintln!("Usage:");
    eprintln!("  xod-rs stats  <dir> [--password <pw>] [--app-key <key>]");
    eprintln!("  xod-rs verify <dir> [--password <pw>] [--app-key <key>]");
    eprintln!("  xod-rs dump   <dir> [--password <pw>] [--app-key <key>]");
    eprintln!("  xod-rs query  <dir> <sql> [--password <pw>] [--app-key <key>]");
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() < 2 {
        usage();
        return ExitCode::from(2);
    }

    let cmd = args[0].as_str();
    let dir = PathBuf::from(&args[1]);
    let mut sql_arg: Option<String> = None;
    let mut password: Option<String> = None;
    let mut app_key: Option<String> = None;

    let mut i = 2;
    if cmd == "query" {
        if i >= args.len() {
            eprintln!("error: query requires a SQL string");
            usage();
            return ExitCode::from(2);
        }
        sql_arg = Some(args[i].clone());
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
            other => {
                eprintln!("error: unknown option '{other}'");
                usage();
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let db = match open_dir(
        &dir,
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
            match db.query(sql, None) {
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
        other => {
            eprintln!("error: unknown command '{other}'");
            usage();
            ExitCode::from(2)
        }
    }
}
