// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

pub use beamshift_contracts::{SlashCommandDescriptor, normalize_slash_command_name};

pub const COMPACT_COMMAND_NAME: &str = "compact";

#[must_use]
pub fn compact_command_descriptor() -> SlashCommandDescriptor {
    SlashCommandDescriptor {
        name: String::from(COMPACT_COMMAND_NAME),
        description: String::from("Compact conversation context"),
        argument_hint: Some(String::from("[instructions]")),
    }
}

#[must_use]
pub fn normalize_slash_commands(
    commands: impl IntoIterator<Item = SlashCommandDescriptor>,
    include_compact: bool,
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
        if let Some(existing) = by_name.get_mut(name) {
            if existing.description.is_empty() && !description.is_empty() {
                existing.description = description;
            }
            if existing.argument_hint.is_none() && argument_hint.is_some() {
                existing.argument_hint = argument_hint;
            }
        } else {
            drop(by_name.insert(
                name.to_owned(),
                SlashCommandDescriptor {
                    name: name.to_owned(),
                    description,
                    argument_hint,
                },
            ));
        }
    }
    if include_compact && !by_name.contains_key(COMPACT_COMMAND_NAME) {
        drop(by_name.insert(
            String::from(COMPACT_COMMAND_NAME),
            compact_command_descriptor(),
        ));
    }
    by_name.into_values().collect()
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
    use super::{
        COMPACT_COMMAND_NAME, SlashCommandDescriptor, compact_command_descriptor,
        format_slash_command_prompt, normalize_slash_commands,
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
            true,
        );
        assert_eq!(
            commands,
            vec![
                SlashCommandDescriptor {
                    name: String::from("alpha"),
                    description: String::from("Run alpha"),
                    argument_hint: Some(String::from("[target]")),
                },
                compact_command_descriptor(),
                SlashCommandDescriptor {
                    name: String::from("zeta"),
                    description: String::from("Run zeta"),
                    argument_hint: None,
                },
            ]
        );
    }

    #[test]
    fn preserves_harness_compact_descriptor_and_formats_command_prompts() {
        let custom_compact = SlashCommandDescriptor {
            name: String::from(COMPACT_COMMAND_NAME),
            description: String::from("Custom compact description"),
            argument_hint: Some(String::from("<focus>")),
        };
        let commands = normalize_slash_commands(vec![custom_compact.clone()], true);
        assert_eq!(commands, vec![custom_compact]);

        assert_eq!(format_slash_command_prompt("review", ""), "/review");
        assert_eq!(format_slash_command_prompt("review", "   "), "/review");
        assert_eq!(
            format_slash_command_prompt("review", "  focus on sql  "),
            "/review focus on sql"
        );
    }
}
