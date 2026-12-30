// SPDX-License-Identifier: AGPL-3.0-only

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionToolPolicy {
    pub disable_subagents: bool,
    pub disable_tools: bool,
    pub read_only: bool,
}
