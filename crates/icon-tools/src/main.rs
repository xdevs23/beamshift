// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod css_hygiene_check;
mod hand_drawn_icon_check;
mod lucide_sprite;

use std::collections::BTreeSet;
use std::error::Error;
use std::iter;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::lucide_sprite::IconName;

#[derive(Parser)]
#[command(about = "Build and guard the Lucide icon assets of the Beamshift web client")]
struct Cli {
    #[command(subcommand)]
    command: IconCommand,
}

#[derive(Subcommand)]
enum IconCommand {
    BuildSprite {
        #[arg(long)]
        lucide_source: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(required = true)]
        icon_names: Vec<IconName>,
    },
    CheckNoHandDrawnSvgIcons {
        crates_dir: PathBuf,
    },
    CheckCssHygiene {
        web_dir: PathBuf,
    },
}

enum ToolExit {
    Success,
    ViolationsFound,
    Failed,
}

impl From<ToolExit> for ExitCode {
    fn from(exit: ToolExit) -> Self {
        match exit {
            ToolExit::Success => ExitCode::SUCCESS,
            ToolExit::ViolationsFound => ExitCode::from(1),
            ToolExit::Failed => ExitCode::from(2),
        }
    }
}

fn report_failure(error: &dyn Error) -> ToolExit {
    eprintln!("error: {error}");
    for cause in iter::successors(error.source(), |&cause| cause.source()) {
        eprintln!("caused by: {cause}");
    }
    ToolExit::Failed
}

fn build_sprite(lucide_source: &Path, output: &Path, icon_names: Vec<IconName>) -> ToolExit {
    let icon_names: BTreeSet<IconName> = icon_names.into_iter().collect();
    match lucide_sprite::write_sprite(lucide_source, &icon_names, output) {
        Ok(()) => ToolExit::Success,
        Err(error) => report_failure(&error),
    }
}

fn check_no_hand_drawn_svg_icons(crates_dir: &Path) -> ToolExit {
    match hand_drawn_icon_check::find_violations(crates_dir) {
        Ok(violations) if violations.is_empty() => ToolExit::Success,
        Ok(violations) => {
            for violation in &violations {
                eprintln!("{violation}");
            }
            eprintln!("Icons must come from the official Lucide sprite generated at build time.");
            ToolExit::ViolationsFound
        }
        Err(error) => report_failure(&error),
    }
}

fn check_css_hygiene(web_dir: &Path) -> ToolExit {
    match css_hygiene_check::find_violations(web_dir) {
        Ok(violations) if violations.is_empty() => ToolExit::Success,
        Ok(violations) => {
            for violation in &violations {
                eprintln!("{violation}");
            }
            eprintln!(
                "Web styles must stay within the CSS ceiling, avoid raw layout/feature classes, and omit Tailwind dark: variants."
            );
            ToolExit::ViolationsFound
        }
        Err(error) => report_failure(&error),
    }
}

fn main() -> ExitCode {
    let exit = match Cli::parse().command {
        IconCommand::BuildSprite {
            lucide_source,
            output,
            icon_names,
        } => build_sprite(&lucide_source, &output, icon_names),
        IconCommand::CheckNoHandDrawnSvgIcons { crates_dir } => {
            check_no_hand_drawn_svg_icons(&crates_dir)
        }
        IconCommand::CheckCssHygiene { web_dir } => check_css_hygiene(&web_dir),
    };
    exit.into()
}
