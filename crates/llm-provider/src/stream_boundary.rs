// SPDX-License-Identifier: AGPL-3.0-only

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use beamshift_contracts::llm::{HealthEndpointCategory, ProviderInstanceId};
use futures_util::Stream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::LlmError;
use crate::health::{ProviderHealthTracker, SharedInFlightGuard};
use crate::types::StreamEvent;

pub struct StreamBoundary {
    receiver: mpsc::Receiver<Result<StreamEvent, LlmError>>,
    cancel: CancellationToken,
    health: Arc<ProviderHealthTracker>,
    instance_id: ProviderInstanceId,
    category: HealthEndpointCategory,
    in_flight_guard: SharedInFlightGuard,
    driver_handle: Option<JoinHandle<()>>,
    health_recorded: bool,
    terminated: bool,
}

impl StreamBoundary {
    pub(crate) const fn new(
        receiver: mpsc::Receiver<Result<StreamEvent, LlmError>>,
        cancel: CancellationToken,
        health: Arc<ProviderHealthTracker>,
        instance_id: ProviderInstanceId,
        category: HealthEndpointCategory,
        in_flight_guard: SharedInFlightGuard,
        driver_handle: JoinHandle<()>,
    ) -> Self {
        Self {
            receiver,
            cancel,
            health,
            instance_id,
            category,
            in_flight_guard,
            driver_handle: Some(driver_handle),
            health_recorded: false,
            terminated: false,
        }
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub async fn next_event(&mut self) -> Option<Result<StreamEvent, LlmError>> {
        futures_util::StreamExt::next(self).await
    }

    fn release_resources(&mut self) {
        self.terminated = true;
        self.in_flight_guard.release();
    }
}

impl Stream for StreamBoundary {
    type Item = Result<StreamEvent, LlmError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.terminated {
            return Poll::Ready(None);
        }
        if this.cancel.is_cancelled() {
            this.release_resources();
            return Poll::Ready(Some(Err(LlmError::Cancelled)));
        }
        match this.receiver.poll_recv(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(event))) => {
                if matches!(event, StreamEvent::Finish { .. }) {
                    if !this.health_recorded {
                        this.health.record_success(&this.instance_id, this.category);
                        this.health_recorded = true;
                    }
                    this.release_resources();
                }
                Poll::Ready(Some(Ok(event)))
            }
            Poll::Ready(Some(Err(err))) => {
                if !this.health_recorded {
                    this.health
                        .record_error(&this.instance_id, this.category, &err);
                    this.health_recorded = true;
                }
                this.release_resources();
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                this.release_resources();
                Poll::Ready(None)
            }
        }
    }
}

impl Drop for StreamBoundary {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.driver_handle.take() {
            handle.abort();
        }
        self.in_flight_guard.release();
    }
}
