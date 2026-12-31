// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::atomic::{AtomicU64, Ordering};

use beamshift_contracts::{
    HarnessId, ManagerCatalogResponse, ManagerConversationResponse, SlashCommandDescriptor,
    normalize_slash_command_name,
};
use leptos::html::Div;
use leptos::prelude::*;

use crate::icons::IconTerminal;
use crate::manager::pickers::{model_row_class, scroll_row_within_container};
use crate::styles::POP_SHEET;

pub const SLASH_COMMAND_BUSY_ERROR: &str =
    "Wait for the current turn to finish before running a slash command";
pub const SLASH_COMMAND_EXTRAS_ERROR: &str =
    "Remove attached files or quotes before running a slash command";

static NEXT_SLASH_MENU_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashMenuDomIds(u64);

impl SlashMenuDomIds {
    pub fn next() -> Self {
        Self(NEXT_SLASH_MENU_ID.fetch_add(1, Ordering::Relaxed))
    }

    pub fn listbox_id(self) -> String {
        format!("composer-slash-commands-listbox-{}", self.0)
    }

    pub fn option_id(self, index: usize) -> String {
        format!("composer-slash-command-opt-{}-{index}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSlashCommand {
    pub name: String,
    pub args: String,
}

pub fn parse_slash_command_input(draft: &str) -> Option<ParsedSlashCommand> {
    if !draft.starts_with('/') {
        return None;
    }
    let (token, raw_args) = match draft.find(char::is_whitespace) {
        Some(idx) => (&draft[..idx], draft[idx..].trim()),
        None => (draft, ""),
    };
    let name = normalize_slash_command_name(token)?;
    Some(ParsedSlashCommand {
        name: name.to_owned(),
        args: raw_args.to_owned(),
    })
}

pub fn active_slash_query(draft: &str) -> Option<&str> {
    let query = draft.strip_prefix('/')?;
    if query.is_empty() {
        return Some("");
    }
    normalize_slash_command_name(draft).filter(|&normalized| normalized == query)
}

pub fn command_requires_arguments(cmd: &SlashCommandDescriptor) -> bool {
    let Some(hint) = cmd.argument_hint.as_deref().map(str::trim) else {
        return false;
    };
    if hint.is_empty() {
        return false;
    }
    let mut bracket_depth: usize = 0;
    for ch in hint.chars() {
        match ch {
            '[' => bracket_depth += 1,
            ']' if bracket_depth > 0 => bracket_depth -= 1,
            c if c.is_whitespace() => {}
            _ if bracket_depth == 0 => return true,
            _ => {}
        }
    }
    bracket_depth > 0
}

pub fn validate_new_session_slash_command(
    parsed: &ParsedSlashCommand,
    available_commands: &[SlashCommandDescriptor],
    harness_display_name: Option<&str>,
) -> Option<String> {
    let matched = available_commands
        .iter()
        .find(|cmd| cmd.name.eq_ignore_ascii_case(&parsed.name));
    let Some(cmd) = matched else {
        if available_commands.is_empty() {
            return Some(match harness_display_name {
                Some(name) => format!("No slash commands are available for {name}"),
                None => String::from("No slash commands are available for the selected harness"),
            });
        }
        return Some(match harness_display_name {
            Some(name) => format!("Unknown slash command '/{}' for {name}", parsed.name),
            None => format!(
                "Unknown slash command '/{}' for the selected harness",
                parsed.name
            ),
        });
    };
    if parsed.name.eq_ignore_ascii_case("compact")
        && !parsed.args.trim().is_empty()
        && cmd.argument_hint.is_none()
    {
        return Some(match harness_display_name {
            Some(name) => format!("'/compact' does not accept arguments for {name}"),
            None => String::from("'/compact' does not accept arguments for the selected harness"),
        });
    }
    None
}

pub fn filter_slash_commands(
    commands: &[SlashCommandDescriptor],
    query: &str,
) -> Vec<SlashCommandDescriptor> {
    if query.is_empty() {
        return commands.to_vec();
    }
    let needle = query.to_lowercase();
    let mut exact_matches = Vec::new();
    let mut prefix_matches = Vec::new();
    let mut name_substrings = Vec::new();
    let mut desc_substrings = Vec::new();

    for command in commands {
        let name_lower = command.name.to_lowercase();
        if name_lower == needle {
            exact_matches.push(command.clone());
        } else if name_lower.starts_with(&needle) {
            prefix_matches.push(command.clone());
        } else if name_lower.contains(&needle) {
            name_substrings.push(command.clone());
        } else if command.description.to_lowercase().contains(&needle) {
            desc_substrings.push(command.clone());
        }
    }

    exact_matches.extend(prefix_matches);
    exact_matches.extend(name_substrings);
    exact_matches.extend(desc_substrings);
    exact_matches
}

pub fn resolve_available_commands(
    snapshot: Option<&ManagerConversationResponse>,
    catalog: Option<&ManagerCatalogResponse>,
    selected_harness: Option<&HarnessId>,
) -> Vec<SlashCommandDescriptor> {
    let Some(harness) = selected_harness else {
        return Vec::new();
    };
    if let Some(resp) = snapshot
        && resp.active_conversation.is_some()
        && resp
            .settings
            .as_ref()
            .is_some_and(|settings| settings.harness == *harness)
    {
        return resp.available_commands.clone();
    }
    catalog
        .and_then(|cat| cat.harnesses.iter().find(|entry| entry.id == *harness))
        .map_or_else(Vec::new, |entry| entry.commands.clone())
}

pub fn resolve_harness_display_name(
    catalog: Option<&ManagerCatalogResponse>,
    selected_harness: Option<&HarnessId>,
) -> Option<String> {
    let harness = selected_harness?;
    Some(
        catalog
            .and_then(|cat| cat.harnesses.iter().find(|entry| entry.id == *harness))
            .map_or_else(
                || harness.as_str().to_owned(),
                |entry| entry.display_name.clone(),
            ),
    )
}

#[component]
pub fn SlashCommandPopover(
    dom_ids: SlashMenuDomIds,
    filtered: Memo<Vec<SlashCommandDescriptor>>,
    total_available: Memo<usize>,
    query: Memo<String>,
    harness_label: Memo<Option<String>>,
    hi_index: RwSignal<usize>,
    scroll_tick: RwSignal<u64>,
    on_select: Callback<SlashCommandDescriptor>,
) -> impl IntoView {
    let list_ref = NodeRef::<Div>::new();
    let is_empty = Memo::new(move |_| filtered.with(Vec::is_empty));

    view! {
        <div
            class=format!(
                "{POP_SHEET} absolute bottom-[calc(100%+8px)] left-0 right-0 z-[60] flex flex-col overflow-hidden"
            )
            on:mousedown=move |event| event.prevent_default()
            on:click=move |event| event.stop_propagation()
        >
            <div class="flex-none flex items-center justify-between gap-2 px-3 py-2 border-b border-divider text-[11.5px] font-medium text-text-muted">
                <span class="inline-flex items-center gap-1.5 min-w-0">
                    <IconTerminal class="!w-3 !h-3 flex-none" />
                    <span>"Slash commands"</span>
                </span>
                {move || {
                    harness_label.get().map(|label| {
                        view! {
                            <span class="truncate text-text-muted/85">{label}</span>
                        }
                    })
                }}
            </div>
            <div
                node_ref=list_ref
                id=dom_ids.listbox_id()
                role="listbox"
                aria-label="Slash commands"
                class="relative max-h-[260px] overflow-y-auto p-1.5 flex flex-col gap-0.5"
            >
                <Show
                    when=move || !is_empty.get()
                    fallback=move || {
                        let empty_message = move || {
                            if total_available.get() == 0 {
                                match harness_label.get() {
                                    Some(name) => format!("No slash commands available for {name}"),
                                    None => String::from(
                                        "No slash commands available for the selected harness",
                                    ),
                                }
                            } else {
                                format!("No matching slash commands for '/{}'", query.get())
                            }
                        };
                        view! {
                            <div class="py-5 px-3 text-center text-[12.5px] text-text-muted">
                                {empty_message}
                            </div>
                        }
                    }
                >
                    <For
                        each=move || filtered.get()
                        key=|cmd| cmd.name.clone()
                        let:cmd
                    >
                        <SlashCommandOptionRow
                            dom_ids=dom_ids
                            command_name=cmd.name
                            filtered=filtered
                            hi_index=hi_index
                            scroll_tick=scroll_tick
                            list_ref=list_ref
                            on_select=on_select
                        />
                    </For>
                </Show>
            </div>
        </div>
    }
}

#[component]
fn SlashCommandOptionRow(
    dom_ids: SlashMenuDomIds,
    command_name: String,
    filtered: Memo<Vec<SlashCommandDescriptor>>,
    hi_index: RwSignal<usize>,
    scroll_tick: RwSignal<u64>,
    list_ref: NodeRef<Div>,
    on_select: Callback<SlashCommandDescriptor>,
) -> impl IntoView {
    let row_ref = NodeRef::<Div>::new();
    let stored_name = StoredValue::new(command_name);

    let live_entry = Memo::new(move |_| {
        stored_name.with_value(|name| {
            filtered.with(|list| {
                list.iter()
                    .enumerate()
                    .find(|(_, item)| item.name == *name)
                    .map(|(idx, item)| (idx, item.clone()))
            })
        })
    });

    let is_highlighted = Memo::new(move |_| {
        let active = hi_index.get();
        live_entry.with(|entry| entry.as_ref().is_some_and(|(idx, _)| *idx == active))
    });

    let scroll_watch = Effect::new(move |_| {
        let tick = scroll_tick.get();
        if tick > 0
            && is_highlighted.get_untracked()
            && let (Some(row), Some(list)) = (row_ref.get_untracked(), list_ref.get_untracked())
        {
            scroll_row_within_container(row.as_ref(), list.as_ref());
        }
    });
    on_cleanup(move || scroll_watch.stop());

    let row_id =
        move || live_entry.with(|entry| entry.as_ref().map(|(idx, _)| dom_ids.option_id(*idx)));
    let display_name = move || stored_name.with_value(|name| format!("/{name}"));

    view! {
        <div
            node_ref=row_ref
            id=row_id
            role="option"
            aria-selected=move || if is_highlighted.get() { "true" } else { "false" }
            class=move || model_row_class(false, is_highlighted.get())
            on:mousedown=move |event| event.prevent_default()
            on:mouseenter=move |_| {
                if let Some((idx, _)) = live_entry.get_untracked() {
                    hi_index.set(idx);
                }
            }
            on:click=move |event| {
                event.stop_propagation();
                if let Some((_, cmd)) = live_entry.get_untracked() {
                    on_select.run(cmd);
                }
            }
        >
            <div class="flex-1 min-w-0 flex flex-col gap-0.5">
                <div class="flex items-center gap-2 min-w-0 flex-wrap">
                    <span class="font-mono text-[13px] font-semibold text-text-strong leading-[1.3]">
                        {display_name}
                    </span>
                    {move || {
                        live_entry.with(|entry| {
                            entry
                                .as_ref()
                                .and_then(|(_, cmd)| cmd.argument_hint.as_deref())
                                .map(str::trim)
                                .filter(|hint| !hint.is_empty())
                                .map(|hint| {
                                    let hint_text = hint.to_owned();
                                    view! {
                                        <span class="h-5 px-1.5 rounded-[6px] bg-well shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[11px] font-medium text-text-muted inline-flex items-center max-w-full truncate">
                                            {hint_text}
                                        </span>
                                    }
                                })
                        })
                    }}
                </div>
                {move || {
                    live_entry.with(|entry| {
                        entry
                            .as_ref()
                            .map(|(_, cmd)| cmd.description.trim())
                            .filter(|desc| !desc.is_empty())
                            .map(|desc| {
                                let desc_text = desc.to_owned();
                                view! {
                                    <span class="text-[12px] text-text-muted leading-[1.35] truncate">
                                        {desc_text}
                                    </span>
                                }
                            })
                    })
                }}
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        HarnessId, InvalidHarnessId, ManagerCatalogResponse, ManagerConversationDto,
        ManagerConversationResponse, ManagerConversationSettingsDto, ManagerHarnessDto,
        ManagerHistoryWindowDto, ReasoningEffortLevel, SlashCommandDescriptor,
    };

    use super::{
        ParsedSlashCommand, SlashMenuDomIds, active_slash_query, command_requires_arguments,
        filter_slash_commands, parse_slash_command_input, resolve_available_commands,
        resolve_harness_display_name, validate_new_session_slash_command,
    };

    fn cmd(name: &str, description: &str, argument_hint: Option<&str>) -> SlashCommandDescriptor {
        SlashCommandDescriptor {
            name: name.to_owned(),
            description: description.to_owned(),
            argument_hint: argument_hint.map(str::to_owned),
        }
    }

    fn make_harness(id: &HarnessId, commands: Vec<SlashCommandDescriptor>) -> ManagerHarnessDto {
        ManagerHarnessDto {
            id: id.clone(),
            display_name: id.as_str().to_owned(),
            short_label: id.as_str().to_owned(),
            vendor: None,
            package_name: String::new(),
            accent_css_var: String::from("--brand"),
            nonfree: false,
            allowed: true,
            commands,
        }
    }

    fn make_snapshot(
        harness: &HarnessId,
        available_commands: Vec<SlashCommandDescriptor>,
    ) -> ManagerConversationResponse {
        let conv = ManagerConversationDto {
            id: 1,
            project_id: Some(String::from("proj-1")),
            scratch: None,
            parent_id: None,
            inherited_block_count: 0,
            last_processed_block_id: 0,
            created_at: 100,
            board_notifications_enabled: false,
            title: None,
            preview: String::new(),
            last_activity_at: None,
            is_running: false,
            worktree_id: None,
            worktree_branch: None,
            checkout_mode: beamshift_contracts::ConversationCheckoutMode::Worktree,
            checkout_pruned: false,
            task_id: None,
            task_key: None,
            imported_origin: None,
        };
        ManagerConversationResponse {
            conversations: vec![conv.clone()],
            active_conversation: Some(conv),
            blocks: Vec::new(),
            history: ManagerHistoryWindowDto::default(),
            streaming_tails: Vec::new(),
            queued_messages: Vec::new(),
            queued_parked_by_stop: false,
            settings: Some(ManagerConversationSettingsDto {
                harness: harness.clone(),
                model: String::from("m1"),
                reasoning_effort: ReasoningEffortLevel::High,
            }),
            latest_project_settings: None,
            is_running: false,
            has_background_work: false,
            background_tasks: Vec::new(),
            run_status: None,
            subagents: Vec::new(),
            recovery: None,
            owning_vm: None,
            available_commands,
        }
    }

    #[test]
    fn parse_slash_command_input_accepts_column_zero_commands_and_rejects_paths_and_indented_prose()
    {
        assert_eq!(
            parse_slash_command_input("/compact"),
            Some(ParsedSlashCommand {
                name: String::from("compact"),
                args: String::new(),
            })
        );
        assert_eq!(
            parse_slash_command_input("/compact   focus on auth  "),
            Some(ParsedSlashCommand {
                name: String::from("compact"),
                args: String::from("focus on auth"),
            })
        );
        assert_eq!(
            parse_slash_command_input("/compact\nfocus on auth"),
            Some(ParsedSlashCommand {
                name: String::from("compact"),
                args: String::from("focus on auth"),
            })
        );
        assert_eq!(
            parse_slash_command_input("/workflow-skills:hygiene check"),
            Some(ParsedSlashCommand {
                name: String::from("workflow-skills:hygiene"),
                args: String::from("check"),
            })
        );
        assert_eq!(
            parse_slash_command_input("/doesnotexist"),
            Some(ParsedSlashCommand {
                name: String::from("doesnotexist"),
                args: String::new(),
            })
        );

        for non_command in [
            "",
            "   ",
            " /tmp is full",
            "   /compact   focus on auth  ",
            "\t/compact",
            "/",
            "/   ",
            "//compact",
            "/etc/hosts",
            "/home/user/file.rs",
            "/home/simao/foo.rs explain this",
            "hello /compact",
            "plain message",
        ] {
            assert_eq!(
                parse_slash_command_input(non_command),
                None,
                "expected None for {non_command:?}"
            );
        }
    }

    #[test]
    fn active_slash_query_tracks_only_leading_single_segment_token() {
        assert_eq!(active_slash_query("/"), Some(""));
        assert_eq!(active_slash_query("/comp"), Some("comp"));
        assert_eq!(
            active_slash_query("/workflow-skills:hy"),
            Some("workflow-skills:hy")
        );

        for inactive in [
            "",
            "hello",
            " /comp",
            "/ comp",
            "/\t",
            "/compact ",
            "/compact foo",
            "/compact\n",
            "/etc/",
            "/etc/hosts",
            "//",
            "//comp",
            "/comp\u{0000}",
        ] {
            assert_eq!(
                active_slash_query(inactive),
                None,
                "expected None for {inactive:?}"
            );
        }
    }

    #[test]
    fn command_requires_arguments_distinguishes_optional_brackets_from_required_hints() {
        for optional_hint in [
            None,
            Some(""),
            Some("   "),
            Some("[instructions]"),
            Some("  [instructions]  "),
            Some("[focus] [extra]"),
        ] {
            assert!(
                !command_requires_arguments(&cmd("compact", "Compact", optional_hint)),
                "expected optional for {optional_hint:?}"
            );
        }

        for required_hint in [
            Some("<file>"),
            Some("query"),
            Some("<file> [line]"),
            Some("[flag] <target> [extra]"),
            Some("[unclosed"),
        ] {
            assert!(
                command_requires_arguments(&cmd("open", "Open", required_hint)),
                "expected required for {required_hint:?}"
            );
        }
    }

    #[test]
    fn validate_new_session_slash_command_rejects_unknown_and_unsupported_compact_args() {
        let cc_commands = vec![cmd("compact", "Compact", Some("[instructions]"))];
        let codex_commands = vec![cmd("compact", "Compact", None)];

        assert_eq!(
            validate_new_session_slash_command(
                &ParsedSlashCommand {
                    name: String::from("compact"),
                    args: String::from("keep auth"),
                },
                &cc_commands,
                Some("Claude Code"),
            ),
            None
        );
        assert_eq!(
            validate_new_session_slash_command(
                &ParsedSlashCommand {
                    name: String::from("COMPACT"),
                    args: String::new(),
                },
                &codex_commands,
                Some("Codex"),
            ),
            None
        );
        assert_eq!(
            validate_new_session_slash_command(
                &ParsedSlashCommand {
                    name: String::from("compact"),
                    args: String::from("focus on auth"),
                },
                &codex_commands,
                Some("Codex"),
            ),
            Some(String::from(
                "'/compact' does not accept arguments for Codex"
            ))
        );
        assert_eq!(
            validate_new_session_slash_command(
                &ParsedSlashCommand {
                    name: String::from("doesnotexist"),
                    args: String::new(),
                },
                &cc_commands,
                Some("Claude Code"),
            ),
            Some(String::from(
                "Unknown slash command '/doesnotexist' for Claude Code"
            ))
        );
        assert_eq!(
            validate_new_session_slash_command(
                &ParsedSlashCommand {
                    name: String::from("compact"),
                    args: String::new(),
                },
                &[],
                Some("Pi"),
            ),
            Some(String::from("No slash commands are available for Pi"))
        );
        assert_eq!(
            validate_new_session_slash_command(
                &ParsedSlashCommand {
                    name: String::from("compact"),
                    args: String::new(),
                },
                &[],
                None,
            ),
            Some(String::from(
                "No slash commands are available for the selected harness"
            ))
        );
    }

    #[test]
    fn slash_menu_dom_ids_are_unique_across_instances() {
        let first = SlashMenuDomIds::next();
        let second = SlashMenuDomIds::next();
        assert_ne!(first, second);
        assert_ne!(first.listbox_id(), second.listbox_id());
        assert_ne!(first.option_id(0), second.option_id(0));
    }

    #[test]
    fn filter_slash_commands_orders_exact_prefix_name_substring_then_description() {
        let commands = vec![
            cmd("clear", "Reset context and review state", None),
            cmd("code-review", "Run automated review", None),
            cmd("review-pr", "Review a pull request", Some("[pr]")),
            cmd("Review", "Review uncommitted changes", Some("[focus]")),
            cmd("compact", "Summarize conversation history", None),
        ];

        assert_eq!(filter_slash_commands(&commands, ""), commands);

        let filtered = filter_slash_commands(&commands, "review");
        let names: Vec<&str> = filtered.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, vec!["Review", "review-pr", "code-review", "clear"]);

        let partial = filter_slash_commands(&commands, "REV");
        let partial_names: Vec<&str> = partial.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(
            partial_names,
            vec!["review-pr", "Review", "code-review", "clear"]
        );

        assert!(filter_slash_commands(&commands, "nonexistent").is_empty());
    }

    #[test]
    fn resolve_available_commands_prefers_matching_snapshot_and_falls_back_to_catalog()
    -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let codex = HarnessId::parse("codex")?;
        let pi = HarnessId::parse("pi")?;

        let live_cc = vec![
            cmd("compact", "Compact live session", None),
            cmd("skill:custom", "Session skill", None),
        ];
        let catalog_cc = vec![cmd("compact", "Catalog compact", None)];
        let catalog_codex = vec![cmd("review", "Codex review", Some("[notes]"))];

        let catalog = ManagerCatalogResponse {
            harnesses: vec![
                make_harness(&cc, catalog_cc.clone()),
                make_harness(&codex, catalog_codex.clone()),
                make_harness(&pi, Vec::new()),
            ],
            models: Vec::new(),
            discovering_harnesses: Vec::new(),
            discovery_statuses: Vec::new(),
            enforce_allowlist: false,
            disabled_models: Vec::new(),
        };
        let snapshot = make_snapshot(&cc, live_cc.clone());

        assert_eq!(
            resolve_available_commands(Some(&snapshot), Some(&catalog), Some(&cc)),
            live_cc
        );
        assert_eq!(
            resolve_available_commands(Some(&snapshot), Some(&catalog), Some(&codex)),
            catalog_codex
        );
        assert_eq!(
            resolve_available_commands(None, Some(&catalog), Some(&cc)),
            catalog_cc
        );
        assert!(resolve_available_commands(Some(&snapshot), Some(&catalog), Some(&pi)).is_empty());
        assert!(resolve_available_commands(Some(&snapshot), Some(&catalog), None).is_empty());

        let empty_live_snapshot = make_snapshot(&cc, Vec::new());
        assert!(
            resolve_available_commands(Some(&empty_live_snapshot), Some(&catalog), Some(&cc))
                .is_empty()
        );
        assert_eq!(
            resolve_harness_display_name(Some(&catalog), Some(&cc)),
            Some(String::from("cc"))
        );
        assert_eq!(resolve_harness_display_name(Some(&catalog), None), None);
        Ok(())
    }
}
