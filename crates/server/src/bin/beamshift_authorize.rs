// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use beamshift_core::auth::{AuthStore, DEFAULT_TOKEN_TTL_SECS};
use beamshift_store::SqliteStore;
use clap::Parser;

#[derive(Debug, Parser)]
#[command(name = "beamshift-authorize", version)]
struct Args {
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long)]
    url: Option<String>,
    #[arg(long, default_value_t = 10)]
    ttl_mins: i64,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let data_dir = args.data_dir.unwrap_or_else(default_data_dir);
    let base_url = args
        .url
        .or_else(|| env_non_empty("BEAMSHIFT_URL"))
        .unwrap_or_else(|| String::from("http://127.0.0.1:8787"));
    let base_url = base_url.trim_end_matches('/');
    let ttl_mins = args.ttl_mins.clamp(1, 1_440);
    let ttl_secs = ttl_mins.checked_mul(60).unwrap_or(DEFAULT_TOKEN_TTL_SECS);

    let store = match SqliteStore::open(&data_dir) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("beamshift-authorize: failed to open store: {err}");
            return ExitCode::FAILURE;
        }
    };

    let grant = match store.create_auth_token(ttl_secs) {
        Ok(grant) => grant,
        Err(err) => {
            eprintln!("beamshift-authorize: failed to create access token: {err}");
            return ExitCode::FAILURE;
        }
    };

    println!(
        "Open this one-time link in your browser (expires in {ttl_mins} {}):",
        if ttl_mins == 1 { "minute" } else { "minutes" }
    );
    println!(
        "{base_url}/auth/redeem?token={}",
        grant.token.expose_secret()
    );
    ExitCode::SUCCESS
}

fn default_data_dir() -> PathBuf {
    env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local/share"))
        })
        .unwrap_or_else(|| PathBuf::from(".local/share"))
        .join("beamshift")
}

fn env_non_empty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}
