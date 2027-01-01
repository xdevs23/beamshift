// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{AuthorKindWire, ConversationKindWire, TaskCreatorDto};
use leptos::prelude::*;

use crate::access::{AccessCtx, can_static_project_memo};
use crate::board_form::resolve_author_badge;
use crate::icons::{IconArrowUpRight, IconBot, IconMessageSquare, IconUser};
use crate::sidepane::SidepaneCtx;
use crate::styles::PICKER;
use crate::url_state::{ChatRouteTarget, UrlState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskCreatorJumpTarget {
    ManagerChat { conversation_id: i64 },
    CodingChat { conversation_id: i64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskCreatorPresentation {
    Jump {
        target: TaskCreatorJumpTarget,
        label: String,
        title: String,
        secondary_label: Option<String>,
    },
    UnavailableConversation {
        label: &'static str,
    },
    StaticUser {
        primary_name: String,
        badge_title: Option<String>,
        link_label: Option<String>,
        link_title: Option<String>,
    },
    StaticAgent {
        label: String,
    },
}

pub(crate) fn apply_task_creator_jump(
    url_state: &mut UrlState,
    project_id: String,
    target: TaskCreatorJumpTarget,
) {
    match target {
        TaskCreatorJumpTarget::ManagerChat { conversation_id } => {
            url_state
                .open_project_manager_chat(project_id, ChatRouteTarget::Selected(conversation_id));
        }
        TaskCreatorJumpTarget::CodingChat { conversation_id } => {
            url_state.open_project_headless_chat(project_id, Some(conversation_id));
        }
    }
}

fn creator_secondary_label(author_label: &str, kind: ConversationKindWire) -> Option<String> {
    let trimmed = author_label.trim();
    if trimmed.is_empty() {
        return None;
    }
    let is_default = match kind {
        ConversationKindWire::Manager => trimmed.eq_ignore_ascii_case("Project Manager"),
        ConversationKindWire::Coding => trimmed.eq_ignore_ascii_case("Coding Session"),
        ConversationKindWire::Subagent
        | ConversationKindWire::Scratch
        | ConversationKindWire::Unknown => false,
    };
    (!is_default).then(|| trimmed.to_owned())
}

fn resolve_conversation_presentation(
    conv: &beamshift_contracts::TaskCreatorConversationDto,
    author_label: &str,
) -> TaskCreatorPresentation {
    if !conv.available {
        let label = match conv.kind {
            ConversationKindWire::Manager => "PM chat unavailable",
            ConversationKindWire::Coding => "Session unavailable",
            _ => "Chat unavailable",
        };
        return TaskCreatorPresentation::UnavailableConversation { label };
    }
    let raw_title = conv.title.as_deref().map_or("", str::trim);
    let (target, fallback_label, open_prefix) = match conv.kind {
        ConversationKindWire::Manager => (
            TaskCreatorJumpTarget::ManagerChat {
                conversation_id: conv.conversation_id,
            },
            format!("PM chat #{}", conv.conversation_id),
            "Open PM chat",
        ),
        ConversationKindWire::Coding => (
            TaskCreatorJumpTarget::CodingChat {
                conversation_id: conv.conversation_id,
            },
            format!("Session #{}", conv.conversation_id),
            "Open session",
        ),
        _ => {
            return TaskCreatorPresentation::UnavailableConversation {
                label: "Chat unavailable",
            };
        }
    };
    let label = if raw_title.is_empty() {
        fallback_label
    } else {
        raw_title.to_owned()
    };
    let secondary_label = creator_secondary_label(author_label, conv.kind);
    let base_title = if raw_title.is_empty() {
        format!("{open_prefix} #{}", conv.conversation_id)
    } else {
        format!("{open_prefix}: {raw_title}")
    };
    let title = match secondary_label.as_deref() {
        Some(sub) => format!("{base_title} ({sub})"),
        None => base_title,
    };
    TaskCreatorPresentation::Jump {
        target,
        label,
        title,
        secondary_label,
    }
}

#[must_use]
pub(crate) fn resolve_task_creator_presentation(
    creator: &TaskCreatorDto,
    can_read_manager: bool,
    can_read_vm: bool,
    current_link_id: Option<i64>,
) -> TaskCreatorPresentation {
    if let Some(conv) = creator.conversation.as_ref() {
        let permitted = match conv.kind {
            ConversationKindWire::Manager => can_read_manager,
            ConversationKindWire::Coding => can_read_vm,
            ConversationKindWire::Subagent
            | ConversationKindWire::Scratch
            | ConversationKindWire::Unknown => false,
        };
        if permitted {
            return resolve_conversation_presentation(conv, &creator.author_label);
        }
    }

    match creator.author_kind {
        AuthorKindWire::User => {
            let badge = resolve_author_badge(
                AuthorKindWire::User,
                &creator.author_label,
                creator.actor_link_id,
                creator.actor_link_label.as_deref(),
                current_link_id,
            );
            TaskCreatorPresentation::StaticUser {
                primary_name: badge.primary_name,
                badge_title: badge.badge_title,
                link_label: badge.link_chip,
                link_title: badge.link_chip_title,
            }
        }
        AuthorKindWire::Agent | AuthorKindWire::Unknown => {
            let trimmed = creator.author_label.trim();
            let label = if trimmed.is_empty() {
                String::from("Agent")
            } else {
                trimmed.to_owned()
            };
            TaskCreatorPresentation::StaticAgent { label }
        }
    }
}

fn is_mobile_viewport() -> bool {
    web_sys::window()
        .and_then(|win| win.match_media("(max-width: 767px)").ok().flatten())
        .is_some_and(|list| list.matches())
}

fn render_creator_value(
    sidepane: SidepaneCtx,
    pid: String,
    view_model: TaskCreatorPresentation,
) -> AnyView {
    match view_model {
        TaskCreatorPresentation::Jump {
            target,
            label,
            title,
            secondary_label,
        } => {
            let aria_label = title.clone();
            view! {
                <button
                    type="button"
                    class=format!("{PICKER} w-full [@media(pointer:coarse)]:min-h-11")
                    title=title
                    aria-label=aria_label
                    on:click=move |_| {
                        let nav_pid = pid.clone();
                        sidepane.set_url_state.update(|current| {
                            apply_task_creator_jump(current, nav_pid, target);
                        });
                        if is_mobile_viewport() {
                            sidepane.collapse();
                        }
                    }
                >
                    <IconMessageSquare class="!w-3.5 !h-3.5 flex-none text-text-muted" />
                    <span class="flex-1 min-w-0 text-left overflow-hidden text-ellipsis">
                        {label}
                    </span>
                    {secondary_label.map(|sub| view! {
                        <span class="text-[11.8px] font-normal text-text-muted flex-none max-w-[35%] truncate">
                            {sub}
                        </span>
                    })}
                    <IconArrowUpRight class="!w-3.5 !h-3.5 flex-none text-text-muted" />
                </button>
            }
            .into_any()
        }
        TaskCreatorPresentation::UnavailableConversation { label } => view! {
            <div class="inline-flex items-center gap-2 min-h-8 text-[13px] text-text-muted">
                <IconMessageSquare class="!w-3.5 !h-3.5 flex-none text-text-muted" />
                <span class="truncate">{label}</span>
            </div>
        }
        .into_any(),
        TaskCreatorPresentation::StaticUser {
            primary_name,
            badge_title,
            link_label,
            link_title,
        } => view! {
            <div class="inline-flex items-center gap-2 min-h-8 min-w-0 text-[13px] text-text">
                <IconUser class="!w-3.5 !h-3.5 flex-none text-text-muted" />
                <span class="truncate font-medium" title=badge_title>
                    {primary_name}
                </span>
                {link_label.map(|chip| view! {
                    <span class="text-[12px] text-text-muted truncate" title=link_title>
                        {chip}
                    </span>
                })}
            </div>
        }
        .into_any(),
        TaskCreatorPresentation::StaticAgent { label } => view! {
            <div class="inline-flex items-center gap-2 min-h-8 min-w-0 text-[13px] text-text">
                <IconBot class="!w-3.5 !h-3.5 flex-none text-text-muted" />
                <span class="truncate font-medium">{label}</span>
            </div>
        }
        .into_any(),
    }
}

#[component]
pub(crate) fn TaskCreatorRow(
    sidepane: SidepaneCtx,
    project_id: String,
    creator: Signal<Option<TaskCreatorDto>>,
) -> impl IntoView {
    let can_read_manager =
        can_static_project_memo(project_id.clone(), AccessCtx::can_project_manager_read);
    let can_read_vm = can_static_project_memo(project_id.clone(), AccessCtx::can_project_vm_read);
    let access = use_context::<AccessCtx>();
    let current_link_id =
        Memo::new(move |_| access.and_then(|ctx| ctx.with_resolved(|resolved| resolved.link_id)));

    let presentation = Memo::new(move |_| {
        creator.with(|current| {
            current.as_ref().map(|dto| {
                resolve_task_creator_presentation(
                    dto,
                    can_read_manager.get(),
                    can_read_vm.get(),
                    current_link_id.get(),
                )
            })
        })
    });

    view! {
        {move || {
            let view_model = presentation.get()?;
            let pid = project_id.clone();
            Some(view! {
                <div class="flex flex-col gap-1.5">
                    <div class="flex items-center gap-2 min-h-5">
                        <span class="text-[12.5px] font-medium text-text-muted">"Created by"</span>
                    </div>
                    {render_creator_value(sidepane, pid, view_model)}
                </div>
            })
        }}
    }
}

#[cfg(test)]
mod tests;
