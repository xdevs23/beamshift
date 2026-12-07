// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

use super::rows::{
    EmptyNote, HAIRLINE, MoreRow, PANE_SCROLL, ProjectRow, RowFit, SectionHead, SessionRow,
};
use super::{PaneEntry, SwitcherCtx, SwitcherDialog, SwitcherPane};
use crate::icons::IconPlus;

const FOOTER_BUTTON: &str = "flex-1 min-w-0 min-h-9 max-md:min-h-11 px-2.5 py-2 rounded-[9px] flex items-center gap-2 text-[13px] font-medium text-brand-text whitespace-nowrap hover:bg-hover focus-visible:bg-hover focus-visible:outline-none transition-colors cursor-pointer";

#[component]
pub fn MainPane(ctx: SwitcherCtx) -> impl IntoView {
    let session_note = Signal::derive(move || {
        let running = ctx.sessions.with(|sessions| {
            sessions
                .iter()
                .filter(|entry| entry.status.is_running())
                .count()
        });
        format!("{running} running")
    });

    view! {
        <div data-fit-scroller="" class=PANE_SCROLL>
            <SectionHead title="Projects" note=Signal::stored(String::from("Recently used")) />
            {move || {
                let projects = ctx.projects.get();
                let total = projects.len();
                let shown = ctx.budget.with(|budget| budget.projects);
                if projects.is_empty() {
                    return view! { <EmptyNote text=String::from("No projects added yet.") /> }.into_any();
                }
                let rows = projects
                    .into_iter()
                    .take(shown)
                    .map(|project| view! { <ProjectRow ctx=ctx project=project fit=RowFit::Measured /> })
                    .collect_view();
                view! {
                    <>
                        {rows}
                        {(total > shown).then(|| view! {
                            <MoreRow
                                label=format!("All projects ({total})…")
                                fit=RowFit::Measured
                                on_open=Callback::new(move |()| ctx.open_dialog(SwitcherDialog::AllProjects))
                            />
                        })}
                    </>
                }
                .into_any()
            }}
            <div class=HAIRLINE></div>
            <SectionHead title="Sessions" note=session_note />
            {move || {
                let sessions = ctx.sessions.get();
                let total = sessions.len();
                let shown = ctx.budget.with(|budget| budget.sessions);
                if sessions.is_empty() {
                    return view! { <EmptyNote text=String::from("No running sessions") /> }.into_any();
                }
                let rows = sessions
                    .into_iter()
                    .take(shown)
                    .map(|entry| view! { <SessionRow ctx=ctx entry=entry fit=RowFit::Measured /> })
                    .collect_view();
                view! {
                    <>
                        {rows}
                        {(total > shown).then(|| view! {
                            <MoreRow
                                label=format!("All sessions ({total})…")
                                fit=RowFit::Measured
                                on_open=Callback::new(move |()| ctx.open_dialog(SwitcherDialog::AllSessions))
                            />
                        })}
                    </>
                }
                .into_any()
            }}
        </div>
        <div class=HAIRLINE></div>
        <div class="flex-none flex items-center gap-0.5">
            <button
                type="button"
                data-nav=""
                class=FOOTER_BUTTON
                on:click=move |_| ctx.add_project.run(())
            >
                <IconPlus class="!w-3.5 !h-3.5" />
                <span class="truncate">"Add project"</span>
            </button>
            <span class="w-px h-4 mx-0.5 flex-none bg-border-strong" aria-hidden="true"></span>
            <button
                type="button"
                data-nav=""
                class=FOOTER_BUTTON
                on:click=move |_| ctx.go(SwitcherPane::ChooseProject, PaneEntry::Forward)
            >
                <IconPlus class="!w-3.5 !h-3.5" />
                <span class="truncate">"New session"</span>
            </button>
        </div>
    }
}
