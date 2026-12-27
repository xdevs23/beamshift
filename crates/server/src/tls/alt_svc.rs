// SPDX-License-Identifier: AGPL-3.0-only

use std::time::Duration;

use axum::http::HeaderValue;
use axum::http::header::{ALT_SVC, InvalidHeaderValue};
use axum::response::Response;
use axum::{Router, middleware};
use tokio::sync::watch;

const ALT_SVC_MAX_AGE: Duration = Duration::from_hours(24);

#[derive(Clone)]
pub(super) enum Http3Availability {
    Serving { alt_svc: HeaderValue },
    Suspended,
    Unavailable,
}

impl Http3Availability {
    pub(super) fn serving_on(port: u16) -> Result<Self, InvalidHeaderValue> {
        let alt_svc =
            HeaderValue::try_from(format!("h3=\":{port}\"; ma={}", ALT_SVC_MAX_AGE.as_secs()))?;
        Ok(Self::Serving { alt_svc })
    }

    fn alt_svc(&self) -> Option<HeaderValue> {
        match self {
            Self::Serving { alt_svc } => Some(alt_svc.clone()),
            Self::Suspended => None,
            Self::Unavailable => Some(HeaderValue::from_static("clear")),
        }
    }
}

pub(super) fn advertise_http3(
    router: Router,
    availability: watch::Receiver<Http3Availability>,
) -> Router {
    router.layer(middleware::map_response(move |mut response: Response| {
        let alt_svc = availability.borrow().alt_svc();
        async move {
            if let Some(alt_svc) = alt_svc
                && !response.headers().contains_key(ALT_SVC)
            {
                drop(response.headers_mut().insert(ALT_SVC, alt_svc));
            }
            response
        }
    }))
}
