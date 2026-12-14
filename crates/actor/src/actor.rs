// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::future::{self, Future};

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActorError {
    Stopped,
    ReplyDropped,
}

impl fmt::Display for ActorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopped => formatter.write_str("actor has stopped"),
            Self::ReplyDropped => formatter.write_str("actor dropped reply without responding"),
        }
    }
}

impl Error for ActorError {}

#[derive(Debug)]
pub enum ActorJoinError {
    Panicked(tokio::task::JoinError),
    Cancelled,
}

impl fmt::Display for ActorJoinError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Panicked(err) => write!(formatter, "actor task panicked: {err}"),
            Self::Cancelled => formatter.write_str("actor task was cancelled"),
        }
    }
}

impl Error for ActorJoinError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Panicked(err) => Some(err),
            Self::Cancelled => None,
        }
    }
}

#[derive(Debug)]
pub struct Reply<T> {
    tx: oneshot::Sender<T>,
}

impl<T> Reply<T> {
    #[must_use]
    pub(crate) const fn new(tx: oneshot::Sender<T>) -> Self {
        Self { tx }
    }

    pub fn send(self, value: T) {
        if self.tx.send(value).is_err() {
            tracing::trace!("actor reply receiver closed");
        }
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Continue,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressureLevel {
    None,
    Medium,
    High,
}

pub trait Actor: Send + 'static {
    type Message: Send + 'static;

    fn handle(
        &mut self,
        msg: Self::Message,
        ctx: &mut ActorContext<Self::Message>,
    ) -> impl Future<Output = Control> + Send;

    fn on_reclaim(
        &mut self,
        _level: PressureLevel,
        _ctx: &mut ActorContext<Self::Message>,
    ) -> impl Future<Output = bool> + Send {
        future::ready(false)
    }

    fn on_stop(
        &mut self,
        _ctx: &mut ActorContext<Self::Message>,
    ) -> impl Future<Output = ()> + Send {
        future::ready(())
    }
}

pub struct ActorContext<M> {
    weak_self: WeakActorHandle<M>,
    children: JoinSet<()>,
}

impl<M: Send + 'static> ActorContext<M> {
    #[must_use]
    pub fn weak_self(&self) -> WeakActorHandle<M> {
        self.weak_self.clone()
    }

    pub fn spawn<F>(&mut self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.reap_finished();
        drop(self.children.spawn(fut));
    }

    pub async fn join_children(&mut self) {
        while let Some(res) = self.children.join_next().await {
            if let Err(err) = res {
                tracing::error!(error = %err, "actor child task failed");
            }
        }
    }

    pub fn reap_finished(&mut self) {
        while let Some(res) = self.children.try_join_next() {
            if let Err(err) = res {
                tracing::error!(error = %err, "actor child task failed");
            }
        }
    }

    pub async fn abort_and_drain(&mut self) {
        self.children.abort_all();
        while let Some(res) = self.children.join_next().await {
            if let Err(err) = res
                && !err.is_cancelled()
            {
                tracing::error!(error = %err, "actor child task panicked during shutdown");
            }
        }
    }
}

pub struct ActorHandle<M> {
    tx: mpsc::UnboundedSender<M>,
}

impl<M> Clone for ActorHandle<M> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
        }
    }
}

impl<M> fmt::Debug for ActorHandle<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ActorHandle")
            .field("closed", &self.tx.is_closed())
            .finish()
    }
}

impl<M> ActorHandle<M> {
    pub fn send(&self, msg: M) -> Result<(), ActorError> {
        self.tx.send(msg).map_err(|_| ActorError::Stopped)
    }

    pub async fn ask<R>(&self, build: impl FnOnce(Reply<R>) -> M) -> Result<R, ActorError> {
        let (tx, rx) = oneshot::channel();
        let msg = build(Reply::new(tx));
        self.send(msg)?;
        rx.await.map_err(|_| {
            if self.tx.is_closed() {
                ActorError::Stopped
            } else {
                ActorError::ReplyDropped
            }
        })
    }

    #[must_use]
    pub fn downgrade(&self) -> WeakActorHandle<M> {
        WeakActorHandle {
            tx: self.tx.downgrade(),
        }
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

pub struct WeakActorHandle<M> {
    tx: mpsc::WeakUnboundedSender<M>,
}

impl<M> Clone for WeakActorHandle<M> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
        }
    }
}

impl<M> fmt::Debug for WeakActorHandle<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("WeakActorHandle").finish()
    }
}

impl<M> WeakActorHandle<M> {
    #[must_use]
    pub fn upgrade(&self) -> Option<ActorHandle<M>> {
        self.tx.upgrade().map(|tx| ActorHandle { tx })
    }
}

#[derive(Debug)]
#[must_use]
pub struct ActorRunner {
    stop_tx: Option<oneshot::Sender<()>>,
    join: JoinHandle<()>,
}

impl ActorRunner {
    pub async fn stop(mut self) -> Result<(), ActorJoinError> {
        self.stop_tx = None;
        map_join(self.join.await)
    }

    pub async fn join(self) -> Result<(), ActorJoinError> {
        let keep_stop_open = self.stop_tx;
        let res = map_join(self.join.await);
        drop(keep_stop_open);
        res
    }
}

fn map_join(res: Result<(), tokio::task::JoinError>) -> Result<(), ActorJoinError> {
    match res {
        Ok(()) => Ok(()),
        Err(err) if err.is_cancelled() => Err(ActorJoinError::Cancelled),
        Err(err) => Err(ActorJoinError::Panicked(err)),
    }
}

pub fn spawn_actor<A: Actor>(actor: A) -> (ActorHandle<A::Message>, ActorRunner) {
    spawn_actor_inner(actor, None)
}

pub fn spawn_actor_with_pressure<A: Actor>(
    actor: A,
    pressure: watch::Receiver<PressureLevel>,
) -> (ActorHandle<A::Message>, ActorRunner) {
    spawn_actor_inner(actor, Some(pressure))
}

fn spawn_actor_inner<A: Actor>(
    actor: A,
    pressure: Option<watch::Receiver<PressureLevel>>,
) -> (ActorHandle<A::Message>, ActorRunner) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (stop_tx, stop_rx) = oneshot::channel();
    let handle = ActorHandle { tx };
    let weak_self = handle.downgrade();

    let join = tokio::spawn(run_actor(actor, rx, stop_rx, weak_self, pressure));

    (
        handle,
        ActorRunner {
            stop_tx: Some(stop_tx),
            join,
        },
    )
}

async fn next_pressure_change(
    pressure: &mut Option<watch::Receiver<PressureLevel>>,
) -> Option<PressureLevel> {
    match pressure.as_mut() {
        Some(rx) => match rx.changed().await {
            Ok(()) => Some(*rx.borrow_and_update()),
            Err(_) => None,
        },
        None => future::pending().await,
    }
}

async fn run_actor<A: Actor>(
    mut actor: A,
    mut rx: mpsc::UnboundedReceiver<A::Message>,
    mut stop_rx: oneshot::Receiver<()>,
    weak_self: WeakActorHandle<A::Message>,
    mut pressure: Option<watch::Receiver<PressureLevel>>,
) {
    let mut ctx = ActorContext {
        weak_self,
        children: JoinSet::new(),
    };

    loop {
        ctx.reap_finished();

        let msg = tokio::select! {
            biased;
            stop_result = &mut stop_rx => {
                match stop_result {
                    Ok(()) | Err(_) => break,
                }
            }
            maybe_level = next_pressure_change(&mut pressure) => {
                match maybe_level {
                    Some(PressureLevel::None) => {}
                    Some(level) => {
                        let reclaimed = actor.on_reclaim(level, &mut ctx).await;
                        tracing::debug!(?level, reclaimed, "actor handled memory reclaim");
                    }
                    None => pressure = None,
                }
                continue;
            }
            maybe_msg = rx.recv() => {
                let Some(msg) = maybe_msg else {
                    break;
                };
                msg
            }
        };

        match actor.handle(msg, &mut ctx).await {
            Control::Continue => {}
            Control::Stop => break,
        }
    }

    drop(rx);
    actor.on_stop(&mut ctx).await;
    ctx.abort_and_drain().await;
}
