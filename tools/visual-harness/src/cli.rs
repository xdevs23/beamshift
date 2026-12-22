// SPDX-License-Identifier: AGPL-3.0-only

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use tokio::sync::watch;

use crate::env::{LauncherEnv, parse_port_str};
use crate::error::HarnessResult;
use crate::runner::{SceneRunOptions, run_compare, run_scene_capture};
use crate::scenes::ALL_SCENES;
use crate::selftest::run_self_tests;
use crate::sheet::render_evidence_sheet;

#[derive(Debug, Parser)]
#[command(
    name = "visual-harness",
    about = "Beamshift visual verification harness"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    List,
    Scene {
        name: String,
        #[arg(long)]
        capture: Option<String>,
        #[arg(long)]
        rev: Option<String>,
        #[arg(long = "web-dist")]
        web_dist: Option<PathBuf>,
        #[arg(long, value_parser = parse_port_str)]
        port: Option<u16>,
        #[arg(long)]
        variant: Option<String>,
    },
    Compare {
        before: String,
        after: String,
    },
    Sheet {
        before: String,
        after: String,
        #[arg(long)]
        output: PathBuf,
        #[arg(long = "variant")]
        variants: Vec<String>,
    },
    Test,
}

pub async fn dispatch(
    cli: Cli,
    shutdown_rx: watch::Receiver<Option<&'static str>>,
) -> HarnessResult<bool> {
    let env = LauncherEnv::load()?;
    match cli.command {
        Command::List => {
            for scene in ALL_SCENES {
                println!("{}\t{}", scene.name, scene.purpose);
            }
            Ok(true)
        }
        Command::Scene {
            name,
            capture,
            rev,
            web_dist,
            port,
            variant,
        } => {
            let outcome = run_scene_capture(
                &env,
                SceneRunOptions {
                    scene_name: name,
                    capture_name: capture,
                    rev,
                    web_dist_override: web_dist,
                    port,
                    variant_filter: variant,
                },
                shutdown_rx,
            )
            .await?;
            println!("capture: {}", outcome.capture_name);
            println!("port: {}", outcome.port);
            println!("verdict: {}", if outcome.passed { "PASS" } else { "FAIL" });
            println!("report: {}", outcome.report_rel_path);
            for failure in &outcome.failures {
                eprintln!("FAILURE: {failure}");
            }
            Ok(outcome.passed)
        }
        Command::Compare { before, after } => {
            let outcome = run_compare(&env, &before, &after)?;
            println!("verdict: {}", if outcome.passed { "PASS" } else { "FAIL" });
            println!("report: {}", outcome.report_rel_path);
            for failure in &outcome.failures {
                eprintln!("FAILURE: {failure}");
            }
            Ok(outcome.passed)
        }
        Command::Sheet {
            before,
            after,
            output,
            variants,
        } => {
            let path =
                render_evidence_sheet(&env, &before, &after, &output, &variants, shutdown_rx)
                    .await?;
            println!("{}", env.relative_to_repo(&path));
            Ok(true)
        }
        Command::Test => {
            run_self_tests(&env, shutdown_rx).await?;
            Ok(true)
        }
    }
}
