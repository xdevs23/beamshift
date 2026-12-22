// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod cdp;
mod cli;
mod diff;
mod env;
mod error;
mod measure;
mod png_codec;
mod receipt;
mod report;
mod runner;
mod scenes;
mod selftest;
mod server;
mod sheet;

use std::process::ExitCode;

use clap::Parser;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinHandle;

fn install_signal_watcher() -> (JoinHandle<()>, watch::Receiver<Option<&'static str>>) {
    let (tx, rx) = watch::channel(None);
    let signal_task = tokio::spawn(async move {
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => Some(s),
            Err(err) => {
                eprintln!("failed to install SIGTERM handler: {err}");
                None
            }
        };
        let sig_name = if let Some(term) = sigterm.as_mut() {
            tokio::select! {
                res = tokio::signal::ctrl_c() => {
                    if let Err(err) = res {
                        eprintln!("SIGINT listener error: {err}");
                    }
                    "SIGINT"
                }
                _ = term.recv() => "SIGTERM",
            }
        } else {
            if let Err(err) = tokio::signal::ctrl_c().await {
                eprintln!("SIGINT listener error: {err}");
            }
            "SIGINT"
        };
        if tx.send(Some(sig_name)).is_err() {
            eprintln!("shutdown watcher receiver already closed on {sig_name}");
        }
    });
    (signal_task, rx)
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = cli::Cli::parse();
    let (signal_task, shutdown_rx) = install_signal_watcher();
    let result = cli::dispatch(cli, shutdown_rx).await;
    signal_task.abort();
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}
