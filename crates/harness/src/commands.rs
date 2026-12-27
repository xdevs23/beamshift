// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use beamshift_contracts::HarnessId;
pub use beamshift_contracts::{SlashCommandDescriptor, normalize_slash_command_name};

use crate::descriptor::CompactSupport;
use crate::driver::DriverError;

pub const COMPACT_COMMAND_NAME: &str = "compact";

#[must_use]
pub fn compact_command_descriptor(accepts_instructions: bool) -> SlashCommandDescriptor {
    SlashCommandDescriptor {
        name: String::from(COMPACT_COMMAND_NAME),
        description: String::from("Compact conversation context"),
        argument_hint: accepts_instructions.then(|| String::from("[instructions]")),
    }
}

#[must_use]
pub fn normalize_slash_commands(
    commands: impl IntoIterator<Item = SlashCommandDescriptor>,
    compact: CompactSupport,
) -> Vec<SlashCommandDescriptor> {
    let mut by_name: BTreeMap<String, SlashCommandDescriptor> = BTreeMap::new();
    for raw in commands {
        let Some(name) = normalize_slash_command_name(&raw.name) else {
            continue;
        };
        let description = raw.description.trim().to_owned();
        let argument_hint = raw
            .argument_hint
            .as_deref()
            .map(str::trim)
            .filter(|hint| !hint.is_empty())
            .map(str::to_owned);
        let existing = by_name
            .entry(name.to_owned())
            .or_insert_with(|| SlashCommandDescriptor {
                name: name.to_owned(),
                description: String::new(),
                argument_hint: None,
            });
        if existing.description.is_empty() && !description.is_empty() {
            existing.description = description;
        }
        if existing.argument_hint.is_none() && argument_hint.is_some() {
            existing.argument_hint = argument_hint;
        }
    }
    if compact.supports_in_place_compact() {
        let accepts_instructions = compact.in_place_accepts_instructions();
        let entry = by_name
            .entry(String::from(COMPACT_COMMAND_NAME))
            .or_insert_with(|| compact_command_descriptor(accepts_instructions));
        if !accepts_instructions {
            entry.argument_hint = None;
        }
    }
    by_name.into_values().collect()
}

pub fn validate_advertised_command(
    harness: &HarnessId,
    raw_name: &str,
    commands: &[SlashCommandDescriptor],
) -> Result<String, DriverError> {
    let Some(name) = normalize_slash_command_name(raw_name) else {
        return Err(DriverError::CommandUnsupported {
            harness: harness.clone(),
            command: raw_name.trim().to_owned(),
            reason: String::from("invalid slash command name"),
        });
    };
    if commands.iter().any(|cmd| cmd.name == name) {
        Ok(name.to_owned())
    } else {
        Err(DriverError::CommandUnsupported {
            harness: harness.clone(),
            command: name.to_owned(),
            reason: String::from("command is not available in this session"),
        })
    }
}

#[must_use]
pub fn format_slash_command_prompt(name: &str, args: &str) -> String {
    let trimmed_args = args.trim();
    if trimmed_args.is_empty() {
        format!("/{name}")
    } else {
        format!("/{name} {trimmed_args}")
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{HarnessId, InvalidHarnessId};

    use crate::descriptor::CompactSupport;
    use crate::driver::DriverError;

    use super::{
        COMPACT_COMMAND_NAME, SlashCommandDescriptor, compact_command_descriptor,
        format_slash_command_prompt, normalize_slash_commands, validate_advertised_command,
    };

    #[test]
    fn normalizes_deduplicates_sorts_and_injects_compact_command() {
        let commands = normalize_slash_commands(
            vec![
                SlashCommandDescriptor {
                    name: String::from("/zeta"),
                    description: String::from("  Run zeta  "),
                    argument_hint: Some(String::from("  ")),
                },
                SlashCommandDescriptor {
                    name: String::from("alpha"),
                    description: String::new(),
                    argument_hint: None,
                },
                SlashCommandDescriptor {
                    name: String::from(" /alpha "),
                    description: String::from("Run alpha"),
                    argument_hint: Some(String::from("[target]")),
                },
                SlashCommandDescriptor {
                    name: String::from("bad name"),
                    description: String::from("Rejected"),
                    argument_hint: None,
                },
                SlashCommandDescriptor {
                    name: String::from("bad/path"),
                    description: String::from("Rejected"),
                    argument_hint: None,
                },
            ],
            CompactSupport::InPlace {
                accepts_instructions: true,
            },
        );
        assert_eq!(
            commands,
            vec![
                SlashCommandDescriptor {
                    name: String::from("alpha"),
                    description: String::from("Run alpha"),
                    argument_hint: Some(String::from("[target]")),
                },
                compact_command_descriptor(true),
                SlashCommandDescriptor {
                    name: String::from("zeta"),
                    description: String::from("Run zeta"),
                    argument_hint: None,
                },
            ]
        );
    }

    #[test]
    fn compact_support_controls_injection_and_argument_hint() {
        let custom_compact = SlashCommandDescriptor {
            name: String::from(COMPACT_COMMAND_NAME),
            description: String::from("Custom compact description"),
            argument_hint: Some(String::from("<focus>")),
        };
        let with_instructions = normalize_slash_commands(
            vec![custom_compact.clone()],
            CompactSupport::InPlace {
                accepts_instructions: true,
            },
        );
        assert_eq!(with_instructions, vec![custom_compact]);

        let without_instructions = normalize_slash_commands(
            Vec::new(),
            CompactSupport::InPlace {
                accepts_instructions: false,
            },
        );
        assert_eq!(
            without_instructions,
            vec![compact_command_descriptor(false)]
        );
        assert_eq!(without_instructions[0].argument_hint, None);

        let handoff_only = normalize_slash_commands(Vec::new(), CompactSupport::HandoffOnly);
        assert_eq!(
            handoff_only,
            [] as [beamshift_contracts::SlashCommandDescriptor; 0]
        );

        let unsupported = normalize_slash_commands(Vec::new(), CompactSupport::Unsupported);
        assert_eq!(
            unsupported,
            [] as [beamshift_contracts::SlashCommandDescriptor; 0]
        );

        assert_eq!(format_slash_command_prompt("review", ""), "/review");
        assert_eq!(format_slash_command_prompt("review", "   "), "/review");
        assert_eq!(
            format_slash_command_prompt("review", "  focus on sql  "),
            "/review focus on sql"
        );
    }

    #[test]
    fn validates_advertised_commands() -> Result<(), InvalidHarnessId> {
        let harness = HarnessId::parse("pi")?;
        let commands = vec![SlashCommandDescriptor {
            name: String::from("review"),
            description: String::from("Review changes"),
            argument_hint: None,
        }];

        assert_eq!(
            validate_advertised_command(&harness, " /review ", &commands).ok(),
            Some(String::from("review"))
        );
        assert!(matches!(
            validate_advertised_command(&harness, "/missing", &commands),
            Err(DriverError::CommandUnsupported { command, .. }) if command == "missing"
        ));
        assert!(matches!(
            validate_advertised_command(&harness, "/bad/name", &commands),
            Err(DriverError::CommandUnsupported { .. })
        ));
        Ok(())
    }
}
