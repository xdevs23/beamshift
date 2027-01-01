// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    AuthorKindWire, ConversationKindWire, TaskCreatorConversationDto, TaskCreatorDto,
};

use crate::url_state::{ChatRouteTarget, SessionsView, Stage, UrlState, WorkspaceTarget};

use super::{
    TaskCreatorJumpTarget, TaskCreatorPresentation, apply_task_creator_jump,
    resolve_task_creator_presentation,
};

fn conv_creator(
    kind: ConversationKindWire,
    id: i64,
    title: Option<&str>,
    available: bool,
    author_label: &str,
) -> TaskCreatorDto {
    TaskCreatorDto {
        author_kind: AuthorKindWire::Agent,
        author_label: author_label.to_owned(),
        actor_link_id: None,
        actor_link_label: None,
        conversation: Some(TaskCreatorConversationDto {
            conversation_id: id,
            kind,
            title: title.map(str::to_owned),
            available,
        }),
    }
}

#[test]
fn live_pm_and_coding_creators_resolve_to_jump_targets_and_navigate_url_state() {
    let pm = conv_creator(
        ConversationKindWire::Manager,
        19,
        Some("Release planning"),
        true,
        "Project Manager",
    );
    assert_eq!(
        resolve_task_creator_presentation(&pm, true, false, None),
        TaskCreatorPresentation::Jump {
            target: TaskCreatorJumpTarget::ManagerChat {
                conversation_id: 19,
            },
            label: String::from("Release planning"),
            title: String::from("Open PM chat: Release planning"),
            secondary_label: None,
        }
    );

    let mut url = UrlState::parse_url("/p/proj-1/board/t/42");
    apply_task_creator_jump(
        &mut url,
        String::from("proj-1"),
        TaskCreatorJumpTarget::ManagerChat {
            conversation_id: 19,
        },
    );
    assert_eq!(url.to_url(), "/p/proj-1/chat/19");
    assert_eq!(url.stage(), Stage::Manager);
    assert_eq!(
        url.manager_chat_target(),
        Some(ChatRouteTarget::Selected(19))
    );

    let coding = conv_creator(
        ConversationKindWire::Coding,
        55,
        None,
        true,
        "Coding Session",
    );
    assert_eq!(
        resolve_task_creator_presentation(&coding, false, true, None),
        TaskCreatorPresentation::Jump {
            target: TaskCreatorJumpTarget::CodingChat {
                conversation_id: 55,
            },
            label: String::from("Session #55"),
            title: String::from("Open session #55"),
            secondary_label: None,
        }
    );

    apply_task_creator_jump(
        &mut url,
        String::from("proj-1"),
        TaskCreatorJumpTarget::CodingChat {
            conversation_id: 55,
        },
    );
    assert_eq!(
        url.target,
        WorkspaceTarget::Project {
            id: String::from("proj-1"),
            stage: Stage::Sessions,
            manager_chat: ChatRouteTarget::Latest,
            sessions_view: SessionsView::Chat {
                target: ChatRouteTarget::Selected(55),
            },
            board_item: None,
        }
    );
    assert_eq!(url.to_url(), "/p/proj-1/sessions/chat/55");

    let subagent = conv_creator(
        ConversationKindWire::Manager,
        7,
        Some("Board overhaul"),
        true,
        "planner-1",
    );
    assert_eq!(
        resolve_task_creator_presentation(&subagent, true, false, None),
        TaskCreatorPresentation::Jump {
            target: TaskCreatorJumpTarget::ManagerChat { conversation_id: 7 },
            label: String::from("Board overhaul"),
            title: String::from("Open PM chat: Board overhaul (planner-1)"),
            secondary_label: Some(String::from("planner-1")),
        }
    );
}

#[test]
fn deleted_unpermitted_and_human_creators_never_render_dead_or_private_jumps() {
    let deleted_pm = conv_creator(
        ConversationKindWire::Manager,
        19,
        None,
        false,
        "Project Manager",
    );
    assert_eq!(
        resolve_task_creator_presentation(&deleted_pm, true, true, None),
        TaskCreatorPresentation::UnavailableConversation {
            label: "PM chat unavailable",
        }
    );

    let deleted_coding = conv_creator(
        ConversationKindWire::Coding,
        55,
        None,
        false,
        "Coding Session",
    );
    assert_eq!(
        resolve_task_creator_presentation(&deleted_coding, true, true, None),
        TaskCreatorPresentation::UnavailableConversation {
            label: "Session unavailable",
        }
    );

    let private_pm = conv_creator(
        ConversationKindWire::Manager,
        19,
        Some("Private PM"),
        true,
        "Project Manager",
    );
    assert_eq!(
        resolve_task_creator_presentation(&private_pm, false, true, None),
        TaskCreatorPresentation::StaticAgent {
            label: String::from("Project Manager"),
        }
    );

    let private_coding = conv_creator(
        ConversationKindWire::Coding,
        55,
        Some("Private coding"),
        true,
        "Coding Session",
    );
    assert_eq!(
        resolve_task_creator_presentation(&private_coding, true, false, None),
        TaskCreatorPresentation::StaticAgent {
            label: String::from("Coding Session"),
        }
    );

    let human = TaskCreatorDto {
        author_kind: AuthorKindWire::User,
        author_label: String::from("User"),
        actor_link_id: Some(2),
        actor_link_label: Some(String::from("Owner Laptop")),
        conversation: None,
    };
    assert_eq!(
        resolve_task_creator_presentation(&human, true, true, Some(2)),
        TaskCreatorPresentation::StaticUser {
            primary_name: String::from("You"),
            badge_title: None,
            link_label: Some(String::from("Owner Laptop")),
            link_title: Some(String::from("Access link #2: Owner Laptop")),
        }
    );
}
