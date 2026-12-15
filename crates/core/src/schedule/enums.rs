// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

macro_rules! closed_set_enum {
    (
        $name:ident,
        $error:ident,
        $label:literal,
        { $( $variant:ident => $spelling:literal ),+ $(,)? }
    ) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $( $variant, )+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[ $( Self::$variant, )+ ];

            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $( Self::$variant => $spelling, )+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct $error {
            pub raw: String,
        }

        impl fmt::Display for $error {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "unknown {}: {}", $label, self.raw)
            }
        }

        impl Error for $error {}

        impl FromStr for $name {
            type Err = $error;

            fn from_str(raw: &str) -> Result<Self, Self::Err> {
                match raw {
                    $( $spelling => Ok(Self::$variant), )+
                    other => Err($error {
                        raw: other.to_owned(),
                    }),
                }
            }
        }
    };
}

closed_set_enum!(
    ScheduleOwnerKind,
    ScheduleOwnerKindParseError,
    "schedule owner kind",
    {
        Project => "project",
        Conversation => "conversation",
    }
);

closed_set_enum!(
    ScheduleTriggerKind,
    ScheduleTriggerKindParseError,
    "schedule trigger kind",
    {
        Once => "once",
        Interval => "interval",
        Cron => "cron",
    }
);

closed_set_enum!(
    ScheduleActionKind,
    ScheduleActionKindParseError,
    "schedule action kind",
    {
        WakeManagerConversation => "wake_manager_conversation",
        StartManagerConversation => "start_manager_conversation",
    }
);

closed_set_enum!(
    MisfirePolicy,
    MisfirePolicyParseError,
    "misfire policy",
    {
        Skip => "skip",
        FireOnce => "fire_once",
    }
);

closed_set_enum!(
    OverlapPolicy,
    OverlapPolicyParseError,
    "overlap policy",
    {
        SkipIfBusy => "skip_if_busy",
        Coalesce => "coalesce",
        Queue => "queue",
    }
);

closed_set_enum!(
    ScheduleStatus,
    ScheduleStatusParseError,
    "schedule status",
    {
        Active => "active",
        Paused => "paused",
        Completed => "completed",
        FailedPaused => "failed_paused",
    }
);

closed_set_enum!(
    ScheduleOutcomeKind,
    ScheduleOutcomeKindParseError,
    "schedule outcome kind",
    {
        Succeeded => "succeeded",
        SkippedStopped => "skipped_stopped",
        SkippedBusy => "skipped_busy",
        Coalesced => "coalesced",
        Failed => "failed",
        MisfiredSkipped => "misfired_skipped",
    }
);
