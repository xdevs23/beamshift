// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{ManagerToolKind, first_non_empty_line};

use crate::manager::spine_chains::{QuietStep, ThinkingStep};
use crate::manager::tool_view::{
    InlineWorkingStatus, ShimmerPace, ToolExecution, ToolRunStatus, ToolStableId,
};

const MAX_PREVIEW_CHIPS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CollapsibleToolKind {
    FileRead,
    Search,
    Edit,
    Command,
    BoardRead,
    Web,
    Schema,
}

impl CollapsibleToolKind {
    #[must_use]
    pub(super) const fn from_tool_kind(kind: ManagerToolKind) -> Option<Self> {
        match kind {
            ManagerToolKind::FileRead => Some(Self::FileRead),
            ManagerToolKind::Search => Some(Self::Search),
            ManagerToolKind::Edit => Some(Self::Edit),
            ManagerToolKind::Command => Some(Self::Command),
            ManagerToolKind::BoardRead => Some(Self::BoardRead),
            ManagerToolKind::Web => Some(Self::Web),
            ManagerToolKind::Schema => Some(Self::Schema),
            ManagerToolKind::BoardWrite
            | ManagerToolKind::Think
            | ManagerToolKind::Other
            | ManagerToolKind::Unknown => None,
        }
    }

    #[must_use]
    pub(super) const fn as_manager_tool_kind(self) -> ManagerToolKind {
        match self {
            Self::FileRead => ManagerToolKind::FileRead,
            Self::Search => ManagerToolKind::Search,
            Self::Edit => ManagerToolKind::Edit,
            Self::Command => ManagerToolKind::Command,
            Self::BoardRead => ManagerToolKind::BoardRead,
            Self::Web => ManagerToolKind::Web,
            Self::Schema => ManagerToolKind::Schema,
        }
    }

    #[must_use]
    pub(super) const fn shimmer_pace(self) -> ShimmerPace {
        ShimmerPace::for_tool_kind(self.as_manager_tool_kind())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CollapsibleTool {
    pub kind: CollapsibleToolKind,
    pub tool: ToolExecution,
}

impl CollapsibleTool {
    #[must_use]
    pub(super) fn stable_id(&self) -> ToolStableId {
        self.tool.stable_id()
    }

    #[must_use]
    pub(super) const fn is_running(&self) -> bool {
        matches!(self.tool.status, ToolRunStatus::Running)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ChainDisplayItem {
    Tool(Box<CollapsibleTool>),
    SchemaBatch {
        id: ToolStableId,
        tools: Vec<CollapsibleTool>,
    },
    Thinking(ThinkingStep),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChainIconKind {
    FileRead,
    Search,
    Edit,
    Command,
    BoardRead,
    Web,
    Schema,
    MixedExplore,
    MixedWork,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChainClause {
    pub text: String,
    pub count: usize,
}

impl ChainClause {
    fn new(text: impl Into<String>, count: usize) -> Self {
        Self {
            text: text.into(),
            count,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FittedChainClauses {
    pub visible_clauses: Vec<String>,
    pub hidden_item_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChainHeader {
    pub title: String,
    pub clauses: Vec<ChainClause>,
    pub live_target: Option<String>,
    pub chips: Vec<String>,
    pub overflow_count: usize,
}

impl ChainHeader {
    fn single(title: String, live_target: Option<String>) -> Self {
        let clauses = vec![ChainClause {
            text: title.clone(),
            count: 1,
        }];
        Self {
            title,
            clauses,
            live_target,
            chips: Vec::new(),
            overflow_count: 0,
        }
    }

    fn from_clauses(
        clauses: Vec<ChainClause>,
        live_target: Option<String>,
        chips: Vec<String>,
        overflow_count: usize,
    ) -> Self {
        let title = clauses
            .iter()
            .map(|clause| clause.text.as_str())
            .collect::<Vec<_>>()
            .join(" · ");
        Self {
            title,
            clauses,
            live_target,
            chips,
            overflow_count,
        }
    }
}

fn usize_to_f64(value: usize) -> f64 {
    f64::from(u32::try_from(value).unwrap_or(u32::MAX))
}

#[must_use]
pub(super) fn fit_chain_clauses_to_width(
    clauses: &[ChainClause],
    clause_widths: &[f64],
    sep_width: f64,
    measure_more: impl Fn(usize) -> f64,
    available_width: f64,
) -> FittedChainClauses {
    let all_visible = || FittedChainClauses {
        visible_clauses: clauses.iter().map(|clause| clause.text.clone()).collect(),
        hidden_item_count: 0,
    };
    if clauses.len() <= 1 || clause_widths.len() != clauses.len() || !available_width.is_finite() {
        return all_visible();
    }
    let total_width =
        clause_widths.iter().sum::<f64>() + sep_width * usize_to_f64(clauses.len() - 1);
    if total_width <= available_width {
        return all_visible();
    }
    for visible_count in (1..clauses.len()).rev() {
        let prefix_width = clause_widths[..visible_count].iter().sum::<f64>()
            + sep_width * usize_to_f64(visible_count - 1);
        let hidden_item_count: usize = clauses[visible_count..]
            .iter()
            .map(|clause| clause.count.max(1))
            .sum();
        let needed = prefix_width + sep_width + measure_more(hidden_item_count);
        if needed <= available_width {
            return FittedChainClauses {
                visible_clauses: clauses[..visible_count]
                    .iter()
                    .map(|clause| clause.text.clone())
                    .collect(),
                hidden_item_count,
            };
        }
    }
    let hidden_item_count: usize = clauses[1..].iter().map(|clause| clause.count.max(1)).sum();
    FittedChainClauses {
        visible_clauses: vec![clauses[0].text.clone()],
        hidden_item_count,
    }
}

#[must_use]
pub(super) fn format_fitted_chain_text(fitted: &FittedChainClauses) -> String {
    let mut parts = Vec::with_capacity(
        fitted.visible_clauses.len() + usize::from(fitted.hidden_item_count > 0),
    );
    parts.extend(fitted.visible_clauses.iter().cloned());
    if fitted.hidden_item_count > 0 {
        parts.push(format!("{} more", fitted.hidden_item_count));
    }
    parts.join(" · ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChainPresentation {
    pub header: ChainHeader,
    pub running_pace: Option<ShimmerPace>,
    pub node_icon_kind: ChainIconKind,
    pub display_items: Vec<ChainDisplayItem>,
}

#[must_use]
pub(super) fn plural(count: usize, singular: &str, plural_word: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural_word}")
    }
}

#[must_use]
pub(super) fn normalize_file_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let is_absolute = trimmed.starts_with('/');
    let segments: Vec<&str> = trimmed
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    if segments.is_empty() {
        return if is_absolute {
            String::from("/")
        } else {
            String::new()
        };
    }
    let joined = segments.join("/");
    if is_absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

fn path_basename(normalized_path: &str) -> &str {
    normalized_path
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or(normalized_path)
}

fn tool_file_path(tool: &CollapsibleTool) -> Option<String> {
    let summary = normalize_file_path(&tool.tool.summary);
    if !summary.is_empty() {
        return Some(summary);
    }
    let raw_label = tool.tool.label.trim();
    let stripped = match tool.kind {
        CollapsibleToolKind::Edit => raw_label.strip_prefix("Edited ").unwrap_or(raw_label),
        CollapsibleToolKind::FileRead => raw_label.strip_prefix("Read ").unwrap_or(raw_label),
        _ => raw_label,
    };
    let normalized = normalize_file_path(stripped);
    (!normalized.is_empty()).then_some(normalized)
}

fn search_target_from_label(raw_label: &str) -> Option<&str> {
    let trimmed = raw_label.trim();
    if trimmed.is_empty() {
        return None;
    }
    if matches!(trimmed, "List files" | "Glob" | "Grep" | "Find" | "Search") {
        return Some("workspace");
    }
    for prefix in ["Glob ", "Grep ", "List ", "Find ", "Search "] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let rest = rest.trim();
            return Some(if rest.is_empty() { "workspace" } else { rest });
        }
    }
    Some(trimmed)
}

fn strip_board_read_label_verb(raw_label: &str) -> Option<&str> {
    let trimmed = raw_label.trim();
    if trimmed.is_empty() {
        return None;
    }
    for prefix in ["Read ", "Check ", "List ", "Load "] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let rest = rest.trim();
            if !rest.is_empty() {
                return Some(rest);
            }
        }
    }
    Some(trimmed)
}

fn tool_display_target(tool: &CollapsibleTool) -> Option<String> {
    match tool.kind {
        CollapsibleToolKind::FileRead | CollapsibleToolKind::Edit => {
            tool_file_path(tool).map(|path| path_basename(&path).to_owned())
        }
        CollapsibleToolKind::Search => {
            let summary = tool.tool.summary.trim();
            if !summary.is_empty() {
                return Some(summary.to_owned());
            }
            search_target_from_label(&tool.tool.label).map(str::to_owned)
        }
        CollapsibleToolKind::BoardRead => {
            let summary = tool.tool.summary.trim();
            if !summary.is_empty() {
                return Some(summary.to_owned());
            }
            strip_board_read_label_verb(&tool.tool.label).map(str::to_owned)
        }
        CollapsibleToolKind::Command | CollapsibleToolKind::Web | CollapsibleToolKind::Schema => {
            let label = tool.tool.label.trim();
            if !label.is_empty() {
                return Some(label.to_owned());
            }
            let summary = tool.tool.summary.trim();
            if !summary.is_empty() {
                return Some(summary.to_owned());
            }
            None
        }
    }
}

#[must_use]
pub(super) const fn step_action_verb(kind: CollapsibleToolKind, is_running: bool) -> &'static str {
    let (running, finished) = match kind {
        CollapsibleToolKind::FileRead => ("Reading", "Read"),
        CollapsibleToolKind::Search | CollapsibleToolKind::Web => ("Searching", "Searched"),
        CollapsibleToolKind::Command => ("Running", "Ran"),
        CollapsibleToolKind::BoardRead => ("Checking", "Checked"),
        CollapsibleToolKind::Schema => ("Loading", "Loaded"),
        CollapsibleToolKind::Edit => ("Editing", "Edited"),
    };
    if is_running { running } else { finished }
}

#[must_use]
pub(super) fn step_target_text(tool: &CollapsibleTool) -> String {
    let summary = tool.tool.summary.trim();
    let base = if !summary.is_empty() {
        summary
    } else if !tool.tool.label.trim().is_empty() {
        let raw_label = tool.tool.label.trim();
        match tool.kind {
            CollapsibleToolKind::FileRead => raw_label.strip_prefix("Read ").unwrap_or(raw_label),
            CollapsibleToolKind::Edit => raw_label.strip_prefix("Edited ").unwrap_or(raw_label),
            CollapsibleToolKind::Search => search_target_from_label(raw_label).unwrap_or(raw_label),
            CollapsibleToolKind::BoardRead => {
                strip_board_read_label_verb(raw_label).unwrap_or(raw_label)
            }
            _ => raw_label,
        }
    } else {
        tool.tool.name.as_str()
    };
    if tool.kind == CollapsibleToolKind::Command && !base.starts_with("$ ") {
        format!("$ {base}")
    } else {
        base.to_owned()
    }
}

fn is_beamshift_schema(tool: &CollapsibleTool) -> bool {
    tool.tool.summary.starts_with("beamshift/")
        || tool.tool.summary.starts_with("beamshift_beamshift/")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SchemaNounStyle {
    SingularSchema,
    PluralSchemas,
    GroupTools,
}

impl SchemaNounStyle {
    const fn for_schema_count(count: usize) -> Self {
        if count > 1 {
            Self::PluralSchemas
        } else {
            Self::SingularSchema
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SchemaSummaryScope {
    Standalone,
    MixedGroup,
}

const fn schema_noun(all_board: bool, style: SchemaNounStyle) -> &'static str {
    match (all_board, style) {
        (true, SchemaNounStyle::SingularSchema) => "board tool schema",
        (true, SchemaNounStyle::PluralSchemas) => "board tool schemas",
        (true, SchemaNounStyle::GroupTools) => "board tools",
        (false, SchemaNounStyle::SingularSchema) => "MCP tool schema",
        (false, SchemaNounStyle::PluralSchemas) => "MCP tool schemas",
        (false, SchemaNounStyle::GroupTools) => "MCP tools",
    }
}

struct SchemaToolsSummary {
    any_running: bool,
    total: usize,
    all_board: bool,
}

impl SchemaToolsSummary {
    fn from_tools<'a>(tools: impl IntoIterator<Item = &'a CollapsibleTool>) -> Self {
        let mut total = 0usize;
        let mut any_running = false;
        let mut all_board = true;
        for tool in tools {
            total += 1;
            if !is_beamshift_schema(tool) {
                all_board = false;
            }
            if tool.is_running() {
                any_running = true;
            }
        }
        Self {
            any_running,
            total,
            all_board: total > 0 && all_board,
        }
    }

    fn finished_summary(&self, scope: SchemaSummaryScope) -> String {
        let style = match scope {
            SchemaSummaryScope::MixedGroup => SchemaNounStyle::GroupTools,
            SchemaSummaryScope::Standalone => SchemaNounStyle::for_schema_count(self.total),
        };
        let noun = schema_noun(self.all_board, style);
        format!("Loaded {noun}")
    }

    fn batch_label(&self) -> String {
        let noun = schema_noun(
            self.all_board,
            SchemaNounStyle::for_schema_count(self.total),
        );
        if self.any_running {
            format!("Loading {noun}…")
        } else {
            format!("Loaded {} {noun}", self.total)
        }
    }
}

#[must_use]
pub(super) fn schema_batch_summary(tools: &[CollapsibleTool]) -> (bool, String) {
    let summary = SchemaToolsSummary::from_tools(tools);
    (summary.any_running, summary.batch_label())
}

#[derive(Default)]
struct ToolKindRunCount {
    done: usize,
    running: usize,
}

impl ToolKindRunCount {
    const fn record(&mut self, is_running: bool) {
        if is_running {
            self.running += 1;
        } else {
            self.done += 1;
        }
    }

    const fn total(&self) -> usize {
        self.done + self.running
    }
}

#[derive(Default)]
struct DistinctFileRunCount {
    done_paths: HashSet<String>,
    running_paths: HashSet<String>,
    unnamed_done: usize,
    unnamed_running: usize,
}

impl DistinctFileRunCount {
    fn record(&mut self, path: Option<String>, is_running: bool) {
        match (path, is_running) {
            (Some(norm), true) => {
                self.running_paths.extend(std::iter::once(norm));
            }
            (Some(norm), false) => {
                self.done_paths.extend(std::iter::once(norm));
            }
            (None, true) => self.unnamed_running += 1,
            (None, false) => self.unnamed_done += 1,
        }
    }

    fn total(&self) -> usize {
        self.done_paths.union(&self.running_paths).count()
            + self.unnamed_done
            + self.unnamed_running
    }

    fn running(&self) -> usize {
        self.running_paths.len() + self.unnamed_running
    }

    fn done_only(&self) -> usize {
        self.done_paths.difference(&self.running_paths).count() + self.unnamed_done
    }
}

struct ToolChainCounts<'a> {
    file_reads: DistinctFileRunCount,
    searches: ToolKindRunCount,
    edits: DistinctFileRunCount,
    commands: ToolKindRunCount,
    board_reads: ToolKindRunCount,
    web_lookups: ToolKindRunCount,
    schema_tools: Vec<&'a CollapsibleTool>,
}

impl<'a> ToolChainCounts<'a> {
    fn from_tools(tools: &[&'a CollapsibleTool]) -> Self {
        let mut counts = Self {
            file_reads: DistinctFileRunCount::default(),
            searches: ToolKindRunCount::default(),
            edits: DistinctFileRunCount::default(),
            commands: ToolKindRunCount::default(),
            board_reads: ToolKindRunCount::default(),
            web_lookups: ToolKindRunCount::default(),
            schema_tools: Vec::new(),
        };
        for tool in tools {
            let is_running = tool.is_running();
            match tool.kind {
                CollapsibleToolKind::FileRead => {
                    counts.file_reads.record(tool_file_path(tool), is_running);
                }
                CollapsibleToolKind::Search => counts.searches.record(is_running),
                CollapsibleToolKind::Edit => {
                    counts.edits.record(tool_file_path(tool), is_running);
                }
                CollapsibleToolKind::Command => counts.commands.record(is_running),
                CollapsibleToolKind::BoardRead => counts.board_reads.record(is_running),
                CollapsibleToolKind::Web => counts.web_lookups.record(is_running),
                CollapsibleToolKind::Schema => counts.schema_tools.push(tool),
            }
        }
        counts
    }
}

fn push_counted_action(
    clauses: &mut Vec<ChainClause>,
    done: usize,
    running: usize,
    done_verb: &str,
    running_verb: &str,
    singular: &str,
    plural_word: &str,
) {
    match (done, running) {
        (0, 0) => {}
        (0, active) => clauses.push(ChainClause {
            text: format!("{running_verb} {}", plural(active, singular, plural_word)),
            count: active,
        }),
        (finished, 0) => clauses.push(ChainClause {
            text: format!("{done_verb} {}", plural(finished, singular, plural_word)),
            count: finished,
        }),
        (finished, active) => {
            clauses.push(ChainClause {
                text: format!("{done_verb} {}", plural(finished, singular, plural_word)),
                count: finished,
            });
            clauses.push(ChainClause {
                text: format!("{running_verb} {}", plural(active, singular, plural_word)),
                count: active,
            });
        }
    }
}

fn push_named_activity(
    clauses: &mut Vec<ChainClause>,
    done: usize,
    running: usize,
    single_done: &str,
    single_running: &str,
    singular: &str,
    plural_word: &str,
) {
    match (done, running) {
        (0, 0) => {}
        (1, 0) => clauses.push(ChainClause {
            text: String::from(single_done),
            count: 1,
        }),
        (finished, 0) => clauses.push(ChainClause {
            text: format!("Ran {}", plural(finished, singular, plural_word)),
            count: finished,
        }),
        (0, 1) => clauses.push(ChainClause {
            text: String::from(single_running),
            count: 1,
        }),
        (0, active) => clauses.push(ChainClause {
            text: format!("Running {}", plural(active, singular, plural_word)),
            count: active,
        }),
        (finished, 1) => {
            clauses.push(ChainClause {
                text: format!("Ran {}", plural(finished, singular, plural_word)),
                count: finished,
            });
            clauses.push(ChainClause {
                text: String::from(single_running),
                count: 1,
            });
        }
        (finished, active) => {
            clauses.push(ChainClause {
                text: format!("Ran {}", plural(finished, singular, plural_word)),
                count: finished,
            });
            clauses.push(ChainClause {
                text: format!("Running {}", plural(active, singular, plural_word)),
                count: active,
            });
        }
    }
}

fn push_schema_clause(clauses: &mut Vec<ChainClause>, schema_tools: &[&CollapsibleTool]) {
    if schema_tools.is_empty() {
        return;
    }
    let summary = SchemaToolsSummary::from_tools(schema_tools.iter().copied());
    let text = if summary.any_running {
        let noun = schema_noun(summary.all_board, SchemaNounStyle::GroupTools);
        format!("Loading {noun}")
    } else {
        summary.finished_summary(SchemaSummaryScope::MixedGroup)
    };
    clauses.push(ChainClause::new(text, summary.total.max(1)));
}

fn push_thinking_clauses(clauses: &mut Vec<ChainClause>, thinking_steps: &[&ThinkingStep]) {
    let streaming_thinking = thinking_steps.iter().filter(|step| step.streaming).count();
    let done_thinking = thinking_steps.len().saturating_sub(streaming_thinking);
    match (done_thinking, streaming_thinking) {
        (0, 0) => {}
        (finished, 0) => clauses.push(ChainClause::new(
            plural(finished, "thought", "thoughts"),
            finished,
        )),
        (0, 1) => clauses.push(ChainClause::new("Thinking", 1)),
        (0, active) => clauses.push(ChainClause::new(format!("Thinking ({active})"), active)),
        (finished, active) => {
            clauses.push(ChainClause::new(
                plural(finished, "thought", "thoughts"),
                finished,
            ));
            clauses.push(ChainClause::new("Thinking", active.max(1)));
        }
    }
}

fn format_chain_clauses(
    tools: &[&CollapsibleTool],
    thinking_steps: &[&ThinkingStep],
) -> Vec<ChainClause> {
    let counts = ToolChainCounts::from_tools(tools);
    let mut clauses = Vec::new();
    let files_total = counts.file_reads.total();
    if files_total > 0 {
        let verb = if counts.file_reads.running() > 0 || counts.searches.running > 0 {
            "Exploring"
        } else {
            "Explored"
        };
        clauses.push(ChainClause::new(
            format!("{verb} {}", plural(files_total, "file", "files")),
            files_total,
        ));
    }
    if counts.searches.total() > 0 {
        if files_total > 0 {
            let total = counts.searches.total();
            clauses.push(ChainClause::new(plural(total, "search", "searches"), total));
        } else {
            push_counted_action(
                &mut clauses,
                counts.searches.done,
                counts.searches.running,
                "Ran",
                "Running",
                "search",
                "searches",
            );
        }
    }
    push_counted_action(
        &mut clauses,
        counts.edits.done_only(),
        counts.edits.running(),
        "Edited",
        "Editing",
        "file",
        "files",
    );
    push_counted_action(
        &mut clauses,
        counts.commands.done,
        counts.commands.running,
        "Ran",
        "Running",
        "command",
        "commands",
    );
    push_named_activity(
        &mut clauses,
        counts.board_reads.done,
        counts.board_reads.running,
        "Checked board",
        "Checking board",
        "board check",
        "board checks",
    );
    push_named_activity(
        &mut clauses,
        counts.web_lookups.done,
        counts.web_lookups.running,
        "Searched web",
        "Searching web",
        "web search",
        "web searches",
    );
    push_schema_clause(&mut clauses, &counts.schema_tools);
    push_thinking_clauses(&mut clauses, thinking_steps);
    if clauses.is_empty() {
        vec![ChainClause::new("Explored", 1)]
    } else {
        clauses
    }
}

const fn running_header_title(kind: CollapsibleToolKind) -> &'static str {
    match kind {
        CollapsibleToolKind::FileRead => "Reading…",
        CollapsibleToolKind::Search => "Searching…",
        CollapsibleToolKind::Edit => "Editing…",
        CollapsibleToolKind::Command => "Running…",
        CollapsibleToolKind::BoardRead => "Checking…",
        CollapsibleToolKind::Web => "Searching web…",
        CollapsibleToolKind::Schema => "Loading…",
    }
}

fn has_explicit_search_verb(label: &str) -> bool {
    matches!(label, "List files" | "Glob" | "Grep" | "Find" | "Search")
        || label.starts_with("Glob ")
        || label.starts_with("Grep ")
        || label.starts_with("Find ")
        || label.starts_with("List ")
        || label.starts_with("Search ")
}

fn single_tool_title(tool: &CollapsibleTool) -> String {
    let target = tool_display_target(tool);
    match tool.kind {
        CollapsibleToolKind::FileRead => match target {
            Some(name) => format!("Read {name}"),
            None => String::from("Read file"),
        },
        CollapsibleToolKind::Search => {
            let trimmed_label = tool.tool.label.trim();
            if has_explicit_search_verb(trimmed_label) {
                trimmed_label.to_owned()
            } else {
                match target {
                    Some(query) => format!("Searched {query}"),
                    None => String::from("Searched workspace"),
                }
            }
        }
        CollapsibleToolKind::Edit => match target {
            Some(name) => format!("Edited {name}"),
            None => String::from("Edited file"),
        },
        CollapsibleToolKind::Command => match target {
            Some(cmd) => format!("Ran {cmd}"),
            None => String::from("Ran command"),
        },
        CollapsibleToolKind::BoardRead => {
            if let Some(id) = tool.tool.task_id {
                format!("Checked task #{id}")
            } else if tool.tool.name == "board_get_task" {
                String::from("Checked board task")
            } else {
                let raw_label = tool.tool.label.trim();
                if let Some(rest) = raw_label.strip_prefix("Check ") {
                    format!("Checked {rest}")
                } else if let Some(rest) = raw_label.strip_prefix("List ") {
                    format!("Listed {rest}")
                } else if let Some(rest) = raw_label.strip_prefix("Load ") {
                    format!("Loaded {rest}")
                } else if raw_label.starts_with("Read ") || raw_label.starts_with("Git ") {
                    raw_label.to_owned()
                } else if let Some(label) = target.filter(|item| item != "Board overview") {
                    label
                } else {
                    String::from("Checked board overview")
                }
            }
        }
        CollapsibleToolKind::Web => match target {
            Some(query) => format!("Looked up {query}"),
            None => String::from("Searched web"),
        },
        CollapsibleToolKind::Schema => {
            SchemaToolsSummary::from_tools([tool]).finished_summary(SchemaSummaryScope::Standalone)
        }
    }
}

fn build_chain_header_from_parts(
    tools: &[&CollapsibleTool],
    thinking_steps: &[&ThinkingStep],
    all_schemas: bool,
) -> ChainHeader {
    let running_tool = tools.iter().rev().copied().find(|tool| tool.is_running());
    let streaming_thought = thinking_steps
        .iter()
        .rev()
        .copied()
        .find(|step| step.streaming);

    if thinking_steps.is_empty() && tools.len() == 1 {
        let only = tools[0];
        if only.is_running() {
            let live_target = if only.kind == CollapsibleToolKind::Schema {
                Some(String::from(schema_noun(
                    is_beamshift_schema(only),
                    SchemaNounStyle::SingularSchema,
                )))
            } else {
                tool_display_target(only)
            };
            return ChainHeader::single(String::from(running_header_title(only.kind)), live_target);
        }
        return ChainHeader::single(single_tool_title(only), None);
    }

    if running_tool.is_some() || streaming_thought.is_some() {
        if all_schemas {
            return ChainHeader::single(
                SchemaToolsSummary::from_tools(tools.iter().copied()).batch_label(),
                None,
            );
        }
        let live_target = match (running_tool, streaming_thought) {
            (Some(tool), _) if tool.kind == CollapsibleToolKind::Schema => None,
            (Some(tool), _) => tool_display_target(tool),
            (None, Some(thought)) => first_non_empty_line(&thought.content).map(str::to_owned),
            (None, None) => None,
        };
        return ChainHeader::from_clauses(
            format_chain_clauses(tools, thinking_steps),
            live_target,
            Vec::new(),
            0,
        );
    }

    if all_schemas {
        return ChainHeader::single(
            SchemaToolsSummary::from_tools(tools.iter().copied())
                .finished_summary(SchemaSummaryScope::Standalone),
            None,
        );
    }

    let (chips, overflow_count) = collect_preview_chips(tools);
    ChainHeader::from_clauses(
        format_chain_clauses(tools, thinking_steps),
        None,
        chips,
        overflow_count,
    )
}

#[must_use]
pub(super) fn build_standalone_tool_header(tool: &CollapsibleTool) -> ChainHeader {
    let tools = [tool];
    let all_schemas = tool.kind == CollapsibleToolKind::Schema;
    build_chain_header_from_parts(&tools, &[], all_schemas)
}

fn group_node_kind<'a>(tools: impl IntoIterator<Item = &'a CollapsibleTool>) -> ChainIconKind {
    let mut first_non_schema: Option<CollapsibleToolKind> = None;
    let mut all_same = true;
    let mut all_explore = true;

    for tool in tools {
        if tool.kind == CollapsibleToolKind::Schema {
            continue;
        }
        match first_non_schema {
            None => first_non_schema = Some(tool.kind),
            Some(first) if first != tool.kind => all_same = false,
            Some(_) => {}
        }
        if !matches!(
            tool.kind,
            CollapsibleToolKind::FileRead
                | CollapsibleToolKind::Search
                | CollapsibleToolKind::BoardRead
        ) {
            all_explore = false;
        }
    }

    let Some(first) = first_non_schema else {
        return ChainIconKind::Schema;
    };
    if all_same {
        return match first {
            CollapsibleToolKind::FileRead => ChainIconKind::FileRead,
            CollapsibleToolKind::Search => ChainIconKind::Search,
            CollapsibleToolKind::Edit => ChainIconKind::Edit,
            CollapsibleToolKind::Command => ChainIconKind::Command,
            CollapsibleToolKind::BoardRead => ChainIconKind::BoardRead,
            CollapsibleToolKind::Web => ChainIconKind::Web,
            CollapsibleToolKind::Schema => ChainIconKind::Schema,
        };
    }
    if all_explore {
        ChainIconKind::MixedExplore
    } else {
        ChainIconKind::MixedWork
    }
}

fn flush_schema_batch(buf: &mut Vec<CollapsibleTool>, out: &mut Vec<ChainDisplayItem>) {
    if let Some(first) = buf.first() {
        let id = first.stable_id();
        out.push(ChainDisplayItem::SchemaBatch {
            id,
            tools: std::mem::take(buf),
        });
    }
}

fn build_tool_chain_display_items(
    tools: Vec<CollapsibleTool>,
    all_schemas: bool,
) -> Vec<ChainDisplayItem> {
    if all_schemas {
        return tools
            .into_iter()
            .map(|tool| ChainDisplayItem::Tool(Box::new(tool)))
            .collect();
    }
    let mut items = Vec::new();
    let mut schema_buf = Vec::new();
    for tool in tools {
        if tool.kind == CollapsibleToolKind::Schema {
            schema_buf.push(tool);
        } else {
            flush_schema_batch(&mut schema_buf, &mut items);
            items.push(ChainDisplayItem::Tool(Box::new(tool)));
        }
    }
    flush_schema_batch(&mut schema_buf, &mut items);
    items
}

fn build_activity_chain_display_items(items: Vec<QuietStep>) -> Vec<ChainDisplayItem> {
    let mut out = Vec::new();
    let mut schema_buf = Vec::new();
    for item in items {
        match item {
            QuietStep::Tool(tool) if tool.kind == CollapsibleToolKind::Schema => {
                schema_buf.push(tool);
            }
            QuietStep::Tool(tool) => {
                flush_schema_batch(&mut schema_buf, &mut out);
                out.push(ChainDisplayItem::Tool(Box::new(tool)));
            }
            QuietStep::Thinking(step) => {
                flush_schema_batch(&mut schema_buf, &mut out);
                out.push(ChainDisplayItem::Thinking(step));
            }
        }
    }
    flush_schema_batch(&mut schema_buf, &mut out);
    out
}

fn running_pace_for_parts(
    tools: &[&CollapsibleTool],
    thinking_steps: &[&ThinkingStep],
) -> Option<ShimmerPace> {
    let mut pace = None;
    if thinking_steps.iter().any(|step| step.streaming) {
        return Some(ShimmerPace::Calm);
    }
    for tool in tools {
        if !tool.is_running() {
            continue;
        }
        pace = Some(ShimmerPace::combine(pace, tool.kind.shimmer_pace()));
        if pace == Some(ShimmerPace::Calm) {
            return pace;
        }
    }
    pace
}

#[must_use]
pub(super) fn resolve_chain_header(
    base_header: &ChainHeader,
    base_running_pace: Option<ShimmerPace>,
    inline_working: Option<&InlineWorkingStatus>,
) -> (ChainHeader, Option<ShimmerPace>) {
    if base_running_pace.is_some() {
        return (base_header.clone(), base_running_pace);
    }
    let Some(status) = inline_working else {
        return (base_header.clone(), None);
    };
    let Some(label) = status.trimmed_label() else {
        return (base_header.clone(), None);
    };
    let mut clauses = base_header.clauses.clone();
    clauses.push(ChainClause {
        text: label.to_owned(),
        count: 1,
    });
    let live_target = base_header
        .live_target
        .clone()
        .or_else(|| status.trimmed_detail().map(str::to_owned));
    (
        ChainHeader::from_clauses(clauses, live_target, Vec::new(), 0),
        Some(ShimmerPace::Calm),
    )
}

#[must_use]
pub(super) fn build_tool_chain_presentation(tools: Vec<CollapsibleTool>) -> ChainPresentation {
    let tool_refs: Vec<&CollapsibleTool> = tools.iter().collect();
    let all_schemas = !tool_refs.is_empty()
        && tool_refs
            .iter()
            .all(|tool| tool.kind == CollapsibleToolKind::Schema);
    let running_pace = running_pace_for_parts(&tool_refs, &[]);
    let node_icon_kind = group_node_kind(tool_refs.iter().copied());
    let header = build_chain_header_from_parts(&tool_refs, &[], all_schemas);
    let display_items = build_tool_chain_display_items(tools, all_schemas);
    ChainPresentation {
        header,
        running_pace,
        node_icon_kind,
        display_items,
    }
}

#[must_use]
pub(super) fn build_activity_chain_presentation(items: Vec<QuietStep>) -> ChainPresentation {
    let mut tool_refs = Vec::new();
    let mut thinking_refs = Vec::new();
    for item in &items {
        match item {
            QuietStep::Tool(tool) => tool_refs.push(tool),
            QuietStep::Thinking(step) => thinking_refs.push(step),
        }
    }
    let running_pace = running_pace_for_parts(&tool_refs, &thinking_refs);
    let node_icon_kind = group_node_kind(tool_refs.iter().copied());
    let header = build_chain_header_from_parts(&tool_refs, &thinking_refs, false);
    let display_items = build_activity_chain_display_items(items);
    ChainPresentation {
        header,
        running_pace,
        node_icon_kind,
        display_items,
    }
}

enum ChipSource {
    File(String),
    Text(String),
}

pub(super) fn disambiguate_file_paths(paths: &[&str]) -> HashMap<String, String> {
    let segmented: Vec<(&str, Vec<&str>)> = paths
        .iter()
        .map(|path| {
            let segs: Vec<&str> = path
                .split('/')
                .filter(|segment| !segment.is_empty())
                .collect();
            (*path, segs)
        })
        .collect();

    let mut labels = HashMap::with_capacity(segmented.len());
    for (idx, (path, segs)) in segmented.iter().enumerate() {
        if segs.is_empty() {
            drop(labels.insert((*path).to_owned(), (*path).to_owned()));
            continue;
        }
        let mut depth = 1usize;
        while depth < segs.len() {
            let suffix = &segs[segs.len() - depth..];
            let collides = segmented.iter().enumerate().any(|(other_idx, (_, other))| {
                other_idx != idx && other.len() >= depth && &other[other.len() - depth..] == suffix
            });
            if !collides {
                break;
            }
            depth += 1;
        }
        let label = segs[segs.len() - depth..].join("/");
        drop(labels.insert((*path).to_owned(), label));
    }
    labels
}

fn collect_preview_chips(tools: &[&CollapsibleTool]) -> (Vec<String>, usize) {
    let mut seen_files = HashSet::new();
    let mut seen_text = HashSet::new();
    let mut entries = Vec::new();

    for tool in tools {
        if tool.kind == CollapsibleToolKind::Schema {
            continue;
        }
        match tool.kind {
            CollapsibleToolKind::FileRead | CollapsibleToolKind::Edit => {
                if let Some(norm) = tool_file_path(tool)
                    && seen_files.insert(norm.clone())
                {
                    entries.push(ChipSource::File(norm));
                }
            }
            CollapsibleToolKind::Search
            | CollapsibleToolKind::Command
            | CollapsibleToolKind::BoardRead
            | CollapsibleToolKind::Web => {
                if let Some(text) = tool_display_target(tool)
                    && seen_text.insert(text.clone())
                {
                    entries.push(ChipSource::Text(text));
                }
            }
            CollapsibleToolKind::Schema => {}
        }
    }

    let unique_files: Vec<&str> = entries
        .iter()
        .filter_map(|entry| match entry {
            ChipSource::File(path) => Some(path.as_str()),
            ChipSource::Text(_) => None,
        })
        .collect();
    let file_labels = disambiguate_file_paths(&unique_files);

    let mut unique: Vec<String> = entries
        .into_iter()
        .map(|entry| match entry {
            ChipSource::File(path) => file_labels.get(&path).cloned().unwrap_or(path),
            ChipSource::Text(text) => text,
        })
        .collect();

    let overflow = unique.len().saturating_sub(MAX_PREVIEW_CHIPS);
    unique.truncate(MAX_PREVIEW_CHIPS);
    (unique, overflow)
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::ManagerToolKind;

    use super::{
        ChainClause, ChainDisplayItem, ChainIconKind, CollapsibleTool, CollapsibleToolKind,
        FittedChainClauses, build_activity_chain_presentation, build_standalone_tool_header,
        build_tool_chain_display_items, build_tool_chain_presentation, fit_chain_clauses_to_width,
        format_fitted_chain_text, group_node_kind, normalize_file_path, resolve_chain_header,
        schema_batch_summary, step_action_verb,
    };

    fn clause(text: &str, count: usize) -> ChainClause {
        ChainClause {
            text: text.to_owned(),
            count,
        }
    }
    use crate::manager::spine_chains::{QuietStep, ThinkingStep};
    use crate::manager::tool_view::tests::sample_tool;
    use crate::manager::tool_view::{
        InlineWorkingStatus, ShimmerPace, ThinkingStableId, ToolRunStatus, ToolStableId,
    };

    fn collapsible(
        block_id: i64,
        kind: CollapsibleToolKind,
        label: &str,
        summary: &str,
        status: ToolRunStatus,
    ) -> CollapsibleTool {
        let output = matches!(status, ToolRunStatus::Done).then_some("ok");
        CollapsibleTool {
            kind,
            tool: sample_tool(
                block_id,
                kind.as_manager_tool_kind(),
                label,
                summary,
                status,
                output,
            ),
        }
    }

    fn done(block_id: i64, kind: CollapsibleToolKind, label: &str) -> CollapsibleTool {
        collapsible(block_id, kind, label, label, ToolRunStatus::Done)
    }

    #[test]
    fn collapsible_tool_kind_accepts_only_routine_work_kinds() {
        for kind in [
            ManagerToolKind::FileRead,
            ManagerToolKind::Search,
            ManagerToolKind::Edit,
            ManagerToolKind::Command,
            ManagerToolKind::BoardRead,
            ManagerToolKind::Web,
            ManagerToolKind::Schema,
        ] {
            assert!(CollapsibleToolKind::from_tool_kind(kind).is_some());
        }
        for excluded in [
            ManagerToolKind::BoardWrite,
            ManagerToolKind::Think,
            ManagerToolKind::Other,
            ManagerToolKind::Unknown,
        ] {
            assert_eq!(CollapsibleToolKind::from_tool_kind(excluded), None);
        }
    }

    #[test]
    fn normalizes_paths_deduplicates_file_counts_and_disambiguates_chips() {
        assert_eq!(normalize_file_path("./a.rs"), "a.rs");
        assert_eq!(normalize_file_path("././src//a/./mod.rs/"), "src/a/mod.rs");
        assert_eq!(normalize_file_path("/abs//path/./x.rs"), "/abs/path/x.rs");

        let repeated_edits = vec![
            collapsible(
                1,
                CollapsibleToolKind::Edit,
                "Edited a.rs",
                "a.rs",
                ToolRunStatus::Done,
            ),
            collapsible(
                2,
                CollapsibleToolKind::Edit,
                "Edited a.rs",
                "./a.rs",
                ToolRunStatus::Done,
            ),
            collapsible(
                3,
                CollapsibleToolKind::Edit,
                "Edited a.rs",
                "././a.rs",
                ToolRunStatus::Done,
            ),
            collapsible(
                4,
                CollapsibleToolKind::Edit,
                "Edited a.rs",
                "a.rs",
                ToolRunStatus::Done,
            ),
        ];
        let pres = build_tool_chain_presentation(repeated_edits);
        assert_eq!(pres.header.title, "Edited 1 file");
        assert_eq!(pres.header.chips, vec!["a.rs"]);
        assert_eq!(pres.header.overflow_count, 0);

        let same_basename = vec![
            collapsible(
                10,
                CollapsibleToolKind::FileRead,
                "mod.rs",
                "src/a/mod.rs",
                ToolRunStatus::Done,
            ),
            collapsible(
                11,
                CollapsibleToolKind::FileRead,
                "mod.rs",
                "src/b/mod.rs",
                ToolRunStatus::Done,
            ),
            collapsible(
                12,
                CollapsibleToolKind::FileRead,
                "lib.rs",
                "src/lib.rs",
                ToolRunStatus::Done,
            ),
        ];
        let disambiguated = build_tool_chain_presentation(same_basename);
        assert_eq!(disambiguated.header.title, "Explored 3 files");
        assert_eq!(
            disambiguated.header.chips,
            vec!["a/mod.rs", "b/mod.rs", "lib.rs"]
        );
        assert_eq!(disambiguated.header.overflow_count, 0);
    }

    #[test]
    fn single_running_headers_and_single_empty_targets_format_accurately() {
        let running_cases = [
            (
                10,
                CollapsibleToolKind::FileRead,
                "style.css",
                "crates/web/style.css",
                "Reading…",
                "style.css",
            ),
            (
                11,
                CollapsibleToolKind::Search,
                "shimmer",
                "shimmer",
                "Searching…",
                "shimmer",
            ),
            (
                12,
                CollapsibleToolKind::Edit,
                "Edited spine.rs",
                "crates/web/src/manager/spine.rs",
                "Editing…",
                "spine.rs",
            ),
            (
                13,
                CollapsibleToolKind::Command,
                "cargo test",
                "cargo test",
                "Running…",
                "cargo test",
            ),
            (
                14,
                CollapsibleToolKind::Web,
                "css layout",
                "css layout",
                "Searching web…",
                "css layout",
            ),
            (
                15,
                CollapsibleToolKind::BoardRead,
                "Board overview",
                "Board overview",
                "Checking…",
                "Board overview",
            ),
            (
                16,
                CollapsibleToolKind::Schema,
                "board_get_overview",
                "beamshift/board_get_overview.json",
                "Loading…",
                "board tool schema",
            ),
            (
                17,
                CollapsibleToolKind::Schema,
                "list_issues",
                "tracker/list_issues.json",
                "Loading…",
                "MCP tool schema",
            ),
        ];

        for (id, kind, label, summary, expected_title, expected_target) in running_cases {
            let tool = collapsible(id, kind, label, summary, ToolRunStatus::Running);
            let header = build_standalone_tool_header(&tool);
            assert_eq!(header.title, expected_title);
            assert_eq!(header.live_target.as_deref(), Some(expected_target));
        }

        let empty_cases = [
            (CollapsibleToolKind::FileRead, "Read file"),
            (CollapsibleToolKind::Search, "Searched workspace"),
            (CollapsibleToolKind::Edit, "Edited file"),
            (CollapsibleToolKind::Command, "Ran command"),
            (CollapsibleToolKind::BoardRead, "Checked board overview"),
            (CollapsibleToolKind::Web, "Searched web"),
            (CollapsibleToolKind::Schema, "Loaded MCP tool schema"),
        ];
        for (idx, (kind, expected)) in empty_cases.into_iter().enumerate() {
            let block_id = i64::try_from(idx + 100).unwrap_or(100);
            let tool = collapsible(block_id, kind, "", "", ToolRunStatus::Done);
            let header = build_standalone_tool_header(&tool);
            assert_eq!(header.title, expected);
            assert!(header.chips.is_empty());
        }

        let mut task_read = collapsible(
            200,
            CollapsibleToolKind::BoardRead,
            "",
            "",
            ToolRunStatus::Done,
        );
        task_read.tool.task_id = Some(198);
        assert_eq!(
            build_standalone_tool_header(&task_read).title,
            "Checked task #198"
        );

        let mut unnamed_task_read = collapsible(
            201,
            CollapsibleToolKind::BoardRead,
            "",
            "",
            ToolRunStatus::Done,
        );
        unnamed_task_read.tool.name = String::from("board_get_task");
        assert_eq!(
            build_standalone_tool_header(&unnamed_task_read).title,
            "Checked board task"
        );

        let edit_with_prefixed_label = collapsible(
            202,
            CollapsibleToolKind::Edit,
            "Edited demo.rs",
            "src/demo.rs",
            ToolRunStatus::Done,
        );
        assert_eq!(
            build_standalone_tool_header(&edit_with_prefixed_label).title,
            "Edited demo.rs"
        );
    }

    #[test]
    fn mixed_done_and_running_counts_distinguish_completed_from_active() {
        let two_running_cmds = vec![
            collapsible(
                1,
                CollapsibleToolKind::Command,
                "cmd 1",
                "cmd 1",
                ToolRunStatus::Running,
            ),
            collapsible(
                2,
                CollapsibleToolKind::Command,
                "cmd 2",
                "cmd 2",
                ToolRunStatus::Running,
            ),
        ];
        assert_eq!(
            build_tool_chain_presentation(two_running_cmds).header.title,
            "Running 2 commands"
        );

        let mixed_edits_and_cmds = vec![
            done(10, CollapsibleToolKind::Edit, "a.rs"),
            done(11, CollapsibleToolKind::Edit, "b.rs"),
            done(12, CollapsibleToolKind::Edit, "c.rs"),
            done(13, CollapsibleToolKind::Command, "cargo test"),
            collapsible(
                14,
                CollapsibleToolKind::Command,
                "cargo clippy",
                "cargo clippy",
                ToolRunStatus::Running,
            ),
        ];
        let pres = build_tool_chain_presentation(mixed_edits_and_cmds);
        assert_eq!(
            pres.header.title,
            "Edited 3 files · Ran 1 command · Running 1 command"
        );
        assert_eq!(pres.header.live_target.as_deref(), Some("cargo clippy"));
        assert_eq!(pres.running_pace, Some(ShimmerPace::Calm));

        let mixed_edits_live = vec![
            done(20, CollapsibleToolKind::Edit, "a.rs"),
            done(21, CollapsibleToolKind::Edit, "b.rs"),
            collapsible(
                22,
                CollapsibleToolKind::Edit,
                "c.rs",
                "c.rs",
                ToolRunStatus::Running,
            ),
        ];
        let edit_pres = build_tool_chain_presentation(mixed_edits_live);
        assert_eq!(edit_pres.header.title, "Edited 2 files · Editing 1 file");
        assert_eq!(edit_pres.header.live_target.as_deref(), Some("c.rs"));

        let same_file_edit_again = vec![
            done(23, CollapsibleToolKind::Edit, "a.rs"),
            collapsible(
                24,
                CollapsibleToolKind::Edit,
                "a.rs",
                "./a.rs",
                ToolRunStatus::Running,
            ),
        ];
        assert_eq!(
            build_tool_chain_presentation(same_file_edit_again)
                .header
                .title,
            "Editing 1 file"
        );

        let mixed_explore_live = vec![
            done(30, CollapsibleToolKind::FileRead, "a.rs"),
            done(31, CollapsibleToolKind::FileRead, "b.rs"),
            collapsible(
                32,
                CollapsibleToolKind::Search,
                "needle",
                "needle",
                ToolRunStatus::Running,
            ),
        ];
        let explore_pres = build_tool_chain_presentation(mixed_explore_live);
        assert_eq!(explore_pres.header.title, "Exploring 2 files · 1 search");
        assert_eq!(explore_pres.header.live_target.as_deref(), Some("needle"));
        assert_eq!(explore_pres.running_pace, Some(ShimmerPace::Fast));

        let mixed_searches_live = vec![
            done(40, CollapsibleToolKind::Search, "one"),
            collapsible(
                41,
                CollapsibleToolKind::Search,
                "two",
                "two",
                ToolRunStatus::Running,
            ),
        ];
        assert_eq!(
            build_tool_chain_presentation(mixed_searches_live)
                .header
                .title,
            "Ran 1 search · Running 1 search"
        );

        let mixed_board_live = vec![
            done(42, CollapsibleToolKind::BoardRead, "Board overview"),
            collapsible(
                43,
                CollapsibleToolKind::BoardRead,
                "Task #1",
                "Task #1",
                ToolRunStatus::Running,
            ),
        ];
        assert_eq!(
            build_tool_chain_presentation(mixed_board_live).header.title,
            "Ran 1 board check · Checking board"
        );

        let mixed_web_live = vec![
            done(44, CollapsibleToolKind::Web, "q1"),
            collapsible(
                45,
                CollapsibleToolKind::Web,
                "q2",
                "q2",
                ToolRunStatus::Running,
            ),
        ];
        assert_eq!(
            build_tool_chain_presentation(mixed_web_live).header.title,
            "Ran 1 web search · Searching web"
        );
    }

    #[test]
    fn group_node_kind_and_display_items_cover_all_combinations() {
        let schemas = vec![
            collapsible(
                1,
                CollapsibleToolKind::Schema,
                "board_get_overview",
                "beamshift/board_get_overview.json",
                ToolRunStatus::Done,
            ),
            collapsible(
                2,
                CollapsibleToolKind::Schema,
                "board_get_task",
                "beamshift/board_get_task.json",
                ToolRunStatus::Done,
            ),
        ];
        assert_eq!(group_node_kind(&schemas), ChainIconKind::Schema);
        assert_eq!(
            schema_batch_summary(&schemas),
            (false, String::from("Loaded 2 board tool schemas"))
        );
        let all_schema_items = build_tool_chain_display_items(schemas.clone(), true);
        assert_eq!(all_schema_items.len(), 2);
        assert!(matches!(all_schema_items[0], ChainDisplayItem::Tool(_)));

        let mut mixed_with_schema = schemas;
        mixed_with_schema.push(done(3, CollapsibleToolKind::FileRead, "a.rs"));
        assert_eq!(group_node_kind(&mixed_with_schema), ChainIconKind::FileRead);
        let collapsed = build_tool_chain_display_items(mixed_with_schema, false);
        assert_eq!(collapsed.len(), 2);
        assert!(matches!(
            &collapsed[0],
            ChainDisplayItem::SchemaBatch { id, tools }
                if *id == ToolStableId::Call(String::from("call-1")) && tools.len() == 2
        ));
        assert!(matches!(&collapsed[1], ChainDisplayItem::Tool(_)));

        let mixed_explore = vec![
            done(10, CollapsibleToolKind::FileRead, "a.rs"),
            done(11, CollapsibleToolKind::Search, "foo"),
            done(12, CollapsibleToolKind::BoardRead, "Board overview"),
        ];
        assert_eq!(group_node_kind(&mixed_explore), ChainIconKind::MixedExplore);

        let mixed_work = vec![
            done(20, CollapsibleToolKind::FileRead, "a.rs"),
            done(21, CollapsibleToolKind::Edit, "a.rs"),
        ];
        assert_eq!(group_node_kind(&mixed_work), ChainIconKind::MixedWork);

        let pure_commands = vec![
            done(30, CollapsibleToolKind::Command, "cmd 1"),
            done(31, CollapsibleToolKind::Command, "cmd 2"),
        ];
        assert_eq!(group_node_kind(&pure_commands), ChainIconKind::Command);
    }

    #[test]
    fn activity_chain_presentation_combines_tools_and_thoughts_chronologically() {
        let items = vec![
            QuietStep::Thinking(ThinkingStep {
                id: ThinkingStableId::TurnSlot {
                    turn_anchor: 1,
                    ordinal: 0,
                },
                content: String::from("Inspect files first"),
                streaming: false,
                measured_duration_ms: None,
            }),
            QuietStep::Tool(done(1, CollapsibleToolKind::FileRead, "a.rs")),
            QuietStep::Thinking(ThinkingStep {
                id: ThinkingStableId::TurnSlot {
                    turn_anchor: 1,
                    ordinal: 1,
                },
                content: String::from("Now search references"),
                streaming: false,
                measured_duration_ms: None,
            }),
            QuietStep::Tool(done(2, CollapsibleToolKind::Search, "needle")),
            QuietStep::Tool(done(3, CollapsibleToolKind::FileRead, "b.rs")),
        ];
        let pres = build_activity_chain_presentation(items);
        assert_eq!(
            pres.header.title,
            "Explored 2 files · 1 search · 2 thoughts"
        );
        assert_eq!(pres.header.chips, vec!["a.rs", "needle", "b.rs"]);
        assert_eq!(pres.node_icon_kind, ChainIconKind::MixedExplore);
        assert_eq!(pres.running_pace, None);
        assert_eq!(pres.display_items.len(), 5);
        assert!(matches!(
            pres.display_items[0],
            ChainDisplayItem::Thinking(_)
        ));
        assert!(matches!(pres.display_items[1], ChainDisplayItem::Tool(_)));
        assert!(matches!(
            pres.display_items[2],
            ChainDisplayItem::Thinking(_)
        ));

        let live_items = vec![
            QuietStep::Tool(done(10, CollapsibleToolKind::Command, "cargo fmt")),
            QuietStep::Tool(done(11, CollapsibleToolKind::Command, "cargo test")),
            QuietStep::Thinking(ThinkingStep {
                id: ThinkingStableId::TurnSlot {
                    turn_anchor: 2,
                    ordinal: 0,
                },
                content: String::from("\n  Reviewing output"),
                streaming: true,
                measured_duration_ms: None,
            }),
        ];
        let live_pres = build_activity_chain_presentation(live_items);
        assert_eq!(live_pres.header.title, "Ran 2 commands · Thinking");
        assert_eq!(
            live_pres.header.clauses,
            vec![clause("Ran 2 commands", 2), clause("Thinking", 1)]
        );
        assert_eq!(
            live_pres.header.live_target.as_deref(),
            Some("Reviewing output")
        );
        assert_eq!(live_pres.running_pace, Some(ShimmerPace::Calm));

        let crowded_items = vec![
            QuietStep::Tool(done(20, CollapsibleToolKind::FileRead, "a.rs")),
            QuietStep::Tool(done(21, CollapsibleToolKind::Command, "cmd1")),
            QuietStep::Tool(collapsible(
                22,
                CollapsibleToolKind::Command,
                "rg -i -l foo",
                "rg -i -l foo",
                ToolRunStatus::Running,
            )),
            QuietStep::Tool(done(23, CollapsibleToolKind::BoardRead, "overview")),
            QuietStep::Tool(done(24, CollapsibleToolKind::BoardRead, "task")),
            QuietStep::Tool(done(
                25,
                CollapsibleToolKind::Schema,
                "beamshift/board_get_task.json",
            )),
            QuietStep::Thinking(ThinkingStep {
                id: ThinkingStableId::TurnSlot {
                    turn_anchor: 3,
                    ordinal: 0,
                },
                content: String::from("Step one"),
                streaming: false,
                measured_duration_ms: None,
            }),
            QuietStep::Thinking(ThinkingStep {
                id: ThinkingStableId::TurnSlot {
                    turn_anchor: 3,
                    ordinal: 1,
                },
                content: String::from("Step two"),
                streaming: false,
                measured_duration_ms: None,
            }),
        ];
        let crowded_pres = build_activity_chain_presentation(crowded_items);
        assert_eq!(
            crowded_pres.header.clauses,
            vec![
                clause("Explored 1 file", 1),
                clause("Ran 1 command", 1),
                clause("Running 1 command", 1),
                clause("Ran 2 board checks", 2),
                clause("Loaded board tools", 1),
                clause("2 thoughts", 2),
            ]
        );
        assert!(
            crowded_pres
                .header
                .clauses
                .iter()
                .all(|clause| !clause.text.contains(" · "))
        );
        assert_eq!(
            crowded_pres.header.title,
            "Explored 1 file · Ran 1 command · Running 1 command · Ran 2 board checks · Loaded board tools · 2 thoughts"
        );
        assert_eq!(
            crowded_pres.header.live_target.as_deref(),
            Some("rg -i -l foo")
        );
    }

    #[test]
    fn step_action_verbs_match_running_and_completed_states() {
        for (kind, running, expected) in [
            (CollapsibleToolKind::FileRead, true, "Reading"),
            (CollapsibleToolKind::FileRead, false, "Read"),
            (CollapsibleToolKind::Search, true, "Searching"),
            (CollapsibleToolKind::Search, false, "Searched"),
            (CollapsibleToolKind::Edit, true, "Editing"),
            (CollapsibleToolKind::Edit, false, "Edited"),
            (CollapsibleToolKind::Command, true, "Running"),
            (CollapsibleToolKind::Command, false, "Ran"),
            (CollapsibleToolKind::BoardRead, true, "Checking"),
            (CollapsibleToolKind::BoardRead, false, "Checked"),
            (CollapsibleToolKind::Web, true, "Searching"),
            (CollapsibleToolKind::Web, false, "Searched"),
            (CollapsibleToolKind::Schema, true, "Loading"),
            (CollapsibleToolKind::Schema, false, "Loaded"),
        ] {
            assert_eq!(step_action_verb(kind, running), expected);
        }
    }

    #[test]
    fn inline_working_keeps_calm_pace_suppresses_chips_and_appends_clause_only_during_gaps() {
        let settled_items = vec![
            QuietStep::Tool(done(1, CollapsibleToolKind::FileRead, "a.rs")),
            QuietStep::Tool(done(2, CollapsibleToolKind::FileRead, "b.rs")),
            QuietStep::Tool(done(3, CollapsibleToolKind::Command, "cargo test")),
            QuietStep::Tool(done(4, CollapsibleToolKind::Command, "cargo clippy")),
            QuietStep::Thinking(ThinkingStep {
                id: ThinkingStableId::TurnSlot {
                    turn_anchor: 1,
                    ordinal: 0,
                },
                content: String::from("Verify output"),
                streaming: false,
                measured_duration_ms: None,
            }),
        ];
        let base = build_activity_chain_presentation(settled_items);
        assert_eq!(base.running_pace, None);
        assert_eq!(base.header.chips, vec!["a.rs", "b.rs", "cargo test"]);
        assert_eq!(base.header.overflow_count, 1);

        let working = InlineWorkingStatus {
            label: String::from("Working\u{2026}"),
            detail: None,
            progress_bps: None,
        };
        let (gap_header, gap_pace) =
            resolve_chain_header(&base.header, base.running_pace, Some(&working));
        assert_eq!(gap_pace, Some(ShimmerPace::Calm));
        assert!(gap_header.chips.is_empty());
        assert_eq!(gap_header.overflow_count, 0);
        assert_eq!(gap_header.live_target, None);
        assert_eq!(
            gap_header.clauses,
            vec![
                clause("Explored 2 files", 2),
                clause("Ran 2 commands", 2),
                clause("1 thought", 1),
                clause("Working\u{2026}", 1),
            ]
        );
        assert_eq!(
            gap_header.title,
            "Explored 2 files \u{00b7} Ran 2 commands \u{00b7} 1 thought \u{00b7} Working\u{2026}"
        );

        let compacting = InlineWorkingStatus {
            label: String::from("Compacting conversation\u{2026}"),
            detail: Some(String::from("summarizing session")),
            progress_bps: Some(5_000),
        };
        let (stage_header, stage_pace) =
            resolve_chain_header(&base.header, base.running_pace, Some(&compacting));
        assert_eq!(stage_pace, Some(ShimmerPace::Calm));
        assert_eq!(
            stage_header.title,
            "Explored 2 files \u{00b7} Ran 2 commands \u{00b7} 1 thought \u{00b7} Compacting conversation\u{2026}"
        );
        assert_eq!(
            stage_header.live_target.as_deref(),
            Some("summarizing session")
        );
        assert!(stage_header.chips.is_empty());

        let (settled_header, settled_pace) =
            resolve_chain_header(&base.header, base.running_pace, None);
        assert_eq!(settled_pace, None);
        assert_eq!(settled_header, base.header);

        let blank = InlineWorkingStatus {
            label: String::from("   "),
            detail: Some(String::from("ignored")),
            progress_bps: None,
        };
        let (blank_header, blank_pace) =
            resolve_chain_header(&base.header, base.running_pace, Some(&blank));
        assert_eq!(blank_pace, None);
        assert_eq!(blank_header, base.header);

        let active_tools = vec![
            done(10, CollapsibleToolKind::FileRead, "a.rs"),
            collapsible(
                11,
                CollapsibleToolKind::Search,
                "needle",
                "needle",
                ToolRunStatus::Running,
            ),
        ];
        let active_base = build_tool_chain_presentation(active_tools);
        let (active_header, active_pace) = resolve_chain_header(
            &active_base.header,
            active_base.running_pace,
            Some(&compacting),
        );
        assert_eq!(active_pace, Some(ShimmerPace::Fast));
        assert_eq!(active_header.title, "Exploring 1 file \u{00b7} 1 search");
        assert_eq!(
            active_header.clauses,
            vec![clause("Exploring 1 file", 1), clause("1 search", 1)]
        );
        assert_eq!(active_header.live_target.as_deref(), Some("needle"));
        assert!(active_header.chips.is_empty());

        let finished_standalone = done(20, CollapsibleToolKind::FileRead, "spine.rs");
        let standalone_base = build_standalone_tool_header(&finished_standalone);
        let (standalone_gap, standalone_pace) =
            resolve_chain_header(&standalone_base, None, Some(&compacting));
        assert_eq!(standalone_pace, Some(ShimmerPace::Calm));
        assert_eq!(
            standalone_gap.clauses,
            vec![
                clause("Read spine.rs", 1),
                clause("Compacting conversation\u{2026}", 1),
            ]
        );
        assert_eq!(
            standalone_gap.title,
            "Read spine.rs \u{00b7} Compacting conversation\u{2026}"
        );
        assert_eq!(
            standalone_gap.live_target.as_deref(),
            Some("summarizing session")
        );

        let running_standalone = collapsible(
            21,
            CollapsibleToolKind::FileRead,
            "spine.rs",
            "crates/web/src/manager/spine.rs",
            ToolRunStatus::Running,
        );
        let running_base = build_standalone_tool_header(&running_standalone);
        let (running_resolved, running_pace) = resolve_chain_header(
            &running_base,
            Some(running_standalone.kind.shimmer_pace()),
            Some(&working),
        );
        assert_eq!(running_pace, Some(ShimmerPace::Fast));
        assert_eq!(running_resolved.title, "Reading\u{2026}");
        assert_eq!(running_resolved.live_target.as_deref(), Some("spine.rs"));
    }

    #[test]
    fn fit_chain_clauses_to_width_collapses_tail_into_exact_item_count() {
        let clauses = vec![
            clause("Explored 3 files", 3),
            clause("Edited 1 file", 1),
            clause("Ran 4 commands", 4),
            clause("Running 1 command", 1),
            clause("5 thoughts", 5),
        ];
        let widths = [100.0, 80.0, 105.0, 125.0, 70.0];
        let sep = 12.0;
        let measure_more = |n: usize| if n >= 10 { 54.0 } else { 46.0 };

        let all_fit = fit_chain_clauses_to_width(&clauses, &widths, sep, measure_more, 600.0);
        assert_eq!(
            all_fit,
            FittedChainClauses {
                visible_clauses: clauses.iter().map(|c| c.text.clone()).collect(),
                hidden_item_count: 0,
            }
        );
        assert_eq!(
            format_fitted_chain_text(&all_fit),
            "Explored 3 files · Edited 1 file · Ran 4 commands · Running 1 command · 5 thoughts"
        );

        let three_fit = fit_chain_clauses_to_width(&clauses, &widths, sep, measure_more, 380.0);
        assert_eq!(
            three_fit,
            FittedChainClauses {
                visible_clauses: vec![
                    String::from("Explored 3 files"),
                    String::from("Edited 1 file"),
                    String::from("Ran 4 commands"),
                ],
                hidden_item_count: 6,
            }
        );
        assert_eq!(
            format_fitted_chain_text(&three_fit),
            "Explored 3 files · Edited 1 file · Ran 4 commands · 6 more"
        );

        let two_fit = fit_chain_clauses_to_width(&clauses, &widths, sep, measure_more, 270.0);
        assert_eq!(
            two_fit,
            FittedChainClauses {
                visible_clauses: vec![
                    String::from("Explored 3 files"),
                    String::from("Edited 1 file"),
                ],
                hidden_item_count: 10,
            }
        );
        assert_eq!(
            format_fitted_chain_text(&two_fit),
            "Explored 3 files · Edited 1 file · 10 more"
        );

        let fallback_one = fit_chain_clauses_to_width(&clauses, &widths, sep, measure_more, 140.0);
        assert_eq!(
            fallback_one,
            FittedChainClauses {
                visible_clauses: vec![String::from("Explored 3 files")],
                hidden_item_count: 11,
            }
        );
        assert_eq!(
            format_fitted_chain_text(&fallback_one),
            "Explored 3 files · 11 more"
        );

        let single = vec![clause("Explored 3 files", 3)];
        assert_eq!(
            fit_chain_clauses_to_width(&single, &[100.0], sep, measure_more, 40.0),
            FittedChainClauses {
                visible_clauses: vec![String::from("Explored 3 files")],
                hidden_item_count: 0,
            }
        );

        let zero_count_tail = vec![
            clause("Explored 1 file", 1),
            clause("Loaded board tools", 0),
        ];
        assert_eq!(
            fit_chain_clauses_to_width(&zero_count_tail, &[90.0, 110.0], sep, measure_more, 160.0),
            FittedChainClauses {
                visible_clauses: vec![String::from("Explored 1 file")],
                hidden_item_count: 1,
            }
        );
    }

    #[test]
    fn verb_prefixed_file_read_search_and_git_labels_do_not_double_verbs_in_chains() {
        let read = collapsible(
            301,
            CollapsibleToolKind::FileRead,
            "Read public/flake.nix",
            "public/flake.nix",
            ToolRunStatus::Done,
        );
        assert_eq!(build_standalone_tool_header(&read).title, "Read flake.nix");
        assert_eq!(super::step_target_text(&read), "public/flake.nix");

        let read_no_summary = collapsible(
            302,
            CollapsibleToolKind::FileRead,
            "Read public/flake.nix",
            "",
            ToolRunStatus::Done,
        );
        assert_eq!(
            super::step_target_text(&read_no_summary),
            "public/flake.nix"
        );

        let glob = collapsible(
            303,
            CollapsibleToolKind::Search,
            "Glob *.nix in crates",
            "*.nix in crates",
            ToolRunStatus::Done,
        );
        assert_eq!(
            build_standalone_tool_header(&glob).title,
            "Glob *.nix in crates"
        );
        assert_eq!(super::step_target_text(&glob), "*.nix in crates");

        let running_glob = collapsible(
            304,
            CollapsibleToolKind::Search,
            "Glob *.nix in crates",
            "*.nix in crates",
            ToolRunStatus::Running,
        );
        let running_hdr = build_standalone_tool_header(&running_glob);
        assert_eq!(running_hdr.title, "Searching…");
        assert_eq!(running_hdr.live_target.as_deref(), Some("*.nix in crates"));

        let git_status = collapsible(
            305,
            CollapsibleToolKind::BoardRead,
            "Git status (sub-repo)",
            "Git status (sub-repo)",
            ToolRunStatus::Done,
        );
        assert_eq!(
            build_standalone_tool_header(&git_status).title,
            "Git status (sub-repo)"
        );

        let list_files_empty = collapsible(
            306,
            CollapsibleToolKind::Search,
            "List files",
            "",
            ToolRunStatus::Done,
        );
        assert_eq!(
            build_standalone_tool_header(&list_files_empty).title,
            "List files"
        );
        assert_eq!(super::step_target_text(&list_files_empty), "workspace");

        let list_files_dot = collapsible(
            307,
            CollapsibleToolKind::Search,
            "List files",
            ".",
            ToolRunStatus::Done,
        );
        assert_eq!(
            build_standalone_tool_header(&list_files_dot).title,
            "List files"
        );
        assert_eq!(super::step_target_text(&list_files_dot), ".");

        let bare_glob = collapsible(
            308,
            CollapsibleToolKind::Search,
            "Glob",
            "",
            ToolRunStatus::Done,
        );
        assert_eq!(build_standalone_tool_header(&bare_glob).title, "Glob");
        assert_eq!(super::step_target_text(&bare_glob), "workspace");

        let bare_search = collapsible(
            309,
            CollapsibleToolKind::Search,
            "Search",
            "",
            ToolRunStatus::Done,
        );
        assert_eq!(build_standalone_tool_header(&bare_search).title, "Search");
        assert_eq!(super::step_target_text(&bare_search), "workspace");

        let prefixed_glob_no_summary = collapsible(
            310,
            CollapsibleToolKind::Search,
            "Glob *.rs in src",
            "",
            ToolRunStatus::Done,
        );
        assert_eq!(
            super::step_target_text(&prefixed_glob_no_summary),
            "*.rs in src"
        );

        let multi_search_chain = build_tool_chain_presentation(vec![list_files_empty, bare_glob]);
        assert_eq!(multi_search_chain.header.title, "Ran 2 searches");
        assert_eq!(multi_search_chain.header.chips, vec!["workspace"]);

        let board_overview = collapsible(
            311,
            CollapsibleToolKind::BoardRead,
            "Check board overview",
            "Board overview",
            ToolRunStatus::Done,
        );
        assert_eq!(
            build_standalone_tool_header(&board_overview).title,
            "Checked board overview"
        );
        assert_eq!(super::step_target_text(&board_overview), "Board overview");

        let running_overview = collapsible(
            312,
            CollapsibleToolKind::BoardRead,
            "Check board overview",
            "Board overview",
            ToolRunStatus::Running,
        );
        let running_overview_hdr = build_standalone_tool_header(&running_overview);
        assert_eq!(running_overview_hdr.title, "Checking…");
        assert_eq!(
            running_overview_hdr.live_target.as_deref(),
            Some("Board overview")
        );

        let board_overview_no_summary = collapsible(
            313,
            CollapsibleToolKind::BoardRead,
            "Check board overview",
            "",
            ToolRunStatus::Done,
        );
        assert_eq!(
            super::step_target_text(&board_overview_no_summary),
            "board overview"
        );
    }
}
