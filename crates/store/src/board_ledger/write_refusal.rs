// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_core::board::{TaskStatus, TaskTrack};

#[derive(Debug)]
pub enum TaskWriteRefusal {
    CreateTrackNotAllowed {
        track: TaskTrack,
    },
    TrackNotAllowed {
        id: i64,
        track: TaskTrack,
    },
    TrackChangeNotAllowed {
        id: i64,
        from: TaskTrack,
        to: TaskTrack,
    },
    StatusNotAllowed {
        id: i64,
        status: TaskStatus,
    },
    StatusTransitionNotAllowed {
        id: i64,
        from: TaskStatus,
        to: TaskStatus,
    },
}

impl fmt::Display for TaskWriteRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateTrackNotAllowed { track } => write!(
                formatter,
                "cannot create tasks on the '{track}' track in this session"
            ),
            Self::TrackNotAllowed { id, track } => write!(
                formatter,
                "task #{id} on the '{track}' track cannot be modified by this session"
            ),
            Self::TrackChangeNotAllowed { id, from, to } => write!(
                formatter,
                "task #{id} cannot change track from '{from}' to '{to}' by this session"
            ),
            Self::StatusNotAllowed { id, status } => write!(
                formatter,
                "task #{id} cannot be modified while in status '{status}' by this session"
            ),
            Self::StatusTransitionNotAllowed { id, from, to } => write!(
                formatter,
                "task #{id} cannot be moved from '{from}' to '{to}' by this session"
            ),
        }
    }
}

impl Error for TaskWriteRefusal {}
