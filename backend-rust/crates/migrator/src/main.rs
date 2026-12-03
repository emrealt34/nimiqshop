//! CLI binary `nimiqshop-migrate` for migrating a Go BadgerDB JSONL dump into SQLite WAL.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use migrator::{migrate_file, MigrationOptions};

struct CliArgs {
    input: PathBuf,
    sqlite: PathBuf,
    dry_run: bool,
}

fn print_usage() {
    eprintln!(
        "nimiqshop-migrate {}\n\n\
         USAGE:\n\
         \tnimiqshop-migrate --input <dump.jsonl> --sqlite <target.db> [--dry-run]\n\n\
         OPTIONS:\n\
         \t-i, --input <PATH>    Path to BadgerDB JSONL export file\n\
         \t-s, --sqlite <PATH>   Path to target SQLite WAL database file\n\
         \t    --dry-run         Validate, repair, and report counts without modifying SQLite\n\
         \t-h, --help            Print this help message\n\
         \t-V, --version         Print version information",
        env!("CARGO_PKG_VERSION")
    );
}

fn parse_args() -> Result<Option<CliArgs>, String> {
    let mut args = env::args().skip(1);
    let mut input: Option<PathBuf> = None;
    let mut sqlite: Option<PathBuf> = None;
    let mut dry_run = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("nimiqshop-migrate {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "--dry-run" => {
                dry_run = true;
            }
            "-i" | "--input" => {
                let val = args
                    .next()
                    .ok_or_else(|| "missing value for --input".to_string())?;
                input = Some(PathBuf::from(val));
            }
            "-s" | "--sqlite" => {
                let val = args
                    .next()
                    .ok_or_else(|| "missing value for --sqlite".to_string())?;
                sqlite = Some(PathBuf::from(val));
            }
            other if other.starts_with("--input=") => {
                input = Some(PathBuf::from(&other["--input=".len()..]));
            }
            other if other.starts_with("--sqlite=") => {
                sqlite = Some(PathBuf::from(&other["--sqlite=".len()..]));
            }
            unknown => {
                return Err(format!("unrecognized argument: {unknown}"));
            }
        }
    }

    let input = input.ok_or_else(|| "missing required --input <dump.jsonl>".to_string())?;
    let sqlite = sqlite.unwrap_or_else(|| {
        if dry_run {
            PathBuf::from(":memory:")
        } else {
            PathBuf::new()
        }
    });
    if !dry_run && sqlite.as_os_str().is_empty() {
        return Err("missing required --sqlite <target.db>".to_string());
    }

    Ok(Some(CliArgs {
        input,
        sqlite,
        dry_run,
    }))
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = match parse_args() {
        Ok(Some(c)) => c,
        Ok(None) => return ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}\n");
            print_usage();
            return ExitCode::from(2);
        }
    };

    let options = MigrationOptions {
        dry_run: cli.dry_run,
    };

    match migrate_file(&cli.input, &cli.sqlite, &options) {
        Ok(report) => {
            println!("{report}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("migration failed: {err}");
            ExitCode::FAILURE
        }
    }
}
