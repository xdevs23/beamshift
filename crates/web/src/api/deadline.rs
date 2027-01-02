// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::rc::Rc;

use wasm_bindgen_futures::JsFuture;
use web_sys::{AbortController, AbortSignal, Response, Window};

use super::ClientApiError;
use super::body_prefix::read_body_prefix;
use crate::http_health::{HttpAttempt, HttpRequestFailure, record_server_reached};
use crate::timer::BrowserTimer;

const DEFAULT_REQUEST_TIMEOUT_MS: i32 = 15_000;
const LONG_REQUEST_TIMEOUT_MS: i32 = 130_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RequestTimeout {
    Default,
    Long,
    Interactive,
}

impl RequestTimeout {
    const fn as_millis(self) -> Option<i32> {
        match self {
            Self::Default => Some(DEFAULT_REQUEST_TIMEOUT_MS),
            Self::Long => Some(LONG_REQUEST_TIMEOUT_MS),
            Self::Interactive => None,
        }
    }
}

pub(super) struct RequestDeadline {
    controller: AbortController,
    timer: BrowserTimer,
    expired: bool,
}

impl RequestDeadline {
    pub(super) fn start(
        window: &Window,
        timeout: RequestTimeout,
    ) -> Result<Rc<RefCell<Self>>, ClientApiError> {
        let controller = AbortController::new().map_err(|_| ClientApiError::RequestBuild)?;
        Self::start_with_controller(window, timeout, controller)
    }

    pub(super) fn start_with_controller(
        window: &Window,
        timeout: RequestTimeout,
        controller: AbortController,
    ) -> Result<Rc<RefCell<Self>>, ClientApiError> {
        let deadline = Rc::new_cyclic(|weak| {
            RefCell::new(Self {
                controller,
                timer: BrowserTimer::new(
                    window,
                    weak,
                    |deadline: &mut Self| Some(&mut deadline.timer),
                    |deadline| {
                        let controller = {
                            let mut expiring = deadline.borrow_mut();
                            expiring.expired = true;
                            expiring.controller.clone()
                        };
                        controller.abort();
                    },
                ),
                expired: false,
            })
        });
        if let Some(millis) = timeout.as_millis() {
            deadline
                .borrow_mut()
                .timer
                .arm(millis)
                .map_err(|_| ClientApiError::RequestBuild)?;
        }
        Ok(deadline)
    }

    pub(super) fn signal(&self) -> AbortSignal {
        self.controller.signal()
    }

    fn failure(&self) -> Option<HttpRequestFailure> {
        if self.expired {
            Some(HttpRequestFailure::TimedOut)
        } else if self.signal().aborted() {
            None
        } else {
            Some(HttpRequestFailure::ConnectionLost)
        }
    }
}

pub(super) struct TimedResponse {
    response: Response,
    deadline: Rc<RefCell<RequestDeadline>>,
    body_attempt: HttpAttempt,
}

impl TimedResponse {
    pub(super) async fn receive(
        pending: JsFuture,
        deadline: Rc<RefCell<RequestDeadline>>,
    ) -> Result<Self, ClientApiError> {
        let attempt = HttpAttempt::start();
        match super::await_response(pending).await {
            Ok(response) => {
                record_server_reached();
                Ok(Self {
                    response,
                    deadline,
                    body_attempt: HttpAttempt::start(),
                })
            }
            Err(err) => {
                if err == ClientApiError::Network
                    && let Some(failure) = deadline.borrow().failure()
                {
                    attempt.record_failure(failure);
                }
                Err(err)
            }
        }
    }

    pub(super) fn status(&self) -> u16 {
        self.response.status()
    }

    pub(super) fn ok(&self) -> bool {
        self.response.ok()
    }

    pub(super) async fn read_text(self) -> Result<String, ClientApiError> {
        let body = super::read_text(&self.response).await;
        self.settle_body(body)
    }

    pub(super) async fn read_prefix(self, max_bytes: usize) -> Result<Vec<u8>, ClientApiError> {
        let controller = self.deadline.borrow().controller.clone();
        let body = read_body_prefix(&self.response, &controller, max_bytes).await;
        self.settle_body(body)
    }

    fn settle_body<T>(self, body: Result<T, ClientApiError>) -> Result<T, ClientApiError> {
        let failure = self.deadline.borrow().failure();
        if body.is_err()
            && let Some(HttpRequestFailure::TimedOut) = failure
        {
            self.body_attempt
                .record_failure(HttpRequestFailure::TimedOut);
            return Err(ClientApiError::Network);
        }
        body
    }
}
