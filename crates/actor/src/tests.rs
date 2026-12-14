// SPDX-License-Identifier: AGPL-3.0-only

use std::future::{self, Future};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{oneshot, watch};

use crate::{
    Actor, ActorContext, ActorError, Control, Latest, PressureLevel, Reply, lock_unpoison,
    spawn_actor, spawn_actor_with_pressure, with_locked,
};

enum CounterMsg {
    Add(u64),
    Get(Reply<u64>),
    Ignore(Reply<u64>),
    SpawnChild(oneshot::Sender<String>),
    SpawnAndJoinChild(Arc<AtomicBool>, Reply<()>),
    Quit,
}

struct CounterActor {
    value: u64,
    stopped: Arc<AtomicBool>,
    reclaimed: Option<oneshot::Sender<PressureLevel>>,
}

impl Actor for CounterActor {
    type Message = CounterMsg;

    async fn handle(
        &mut self,
        msg: Self::Message,
        ctx: &mut ActorContext<Self::Message>,
    ) -> Control {
        match msg {
            CounterMsg::Add(delta) => {
                self.value += delta;
                Control::Continue
            }
            CounterMsg::Get(reply) => {
                reply.send(self.value);
                Control::Continue
            }
            CounterMsg::Ignore(reply) => {
                assert!(!reply.is_closed());
                Control::Continue
            }
            CounterMsg::SpawnChild(signal) => {
                ctx.spawn(async move {
                    assert!(signal.send(String::from("started")).is_ok());
                    future::pending::<()>().await;
                });
                Control::Continue
            }
            CounterMsg::SpawnAndJoinChild(completed, reply) => {
                ctx.spawn(async move {
                    tokio::task::yield_now().await;
                    completed.store(true, Ordering::SeqCst);
                });
                ctx.join_children().await;
                reply.send(());
                Control::Continue
            }
            CounterMsg::Quit => Control::Stop,
        }
    }

    fn on_reclaim(
        &mut self,
        level: PressureLevel,
        _ctx: &mut ActorContext<Self::Message>,
    ) -> impl Future<Output = bool> + Send {
        let sent = self
            .reclaimed
            .take()
            .is_some_and(|tx| tx.send(level).is_ok());
        future::ready(sent)
    }

    fn on_stop(
        &mut self,
        _ctx: &mut ActorContext<Self::Message>,
    ) -> impl Future<Output = ()> + Send {
        self.stopped.store(true, Ordering::SeqCst);
        future::ready(())
    }
}

#[tokio::test]
async fn actor_handles_send_ask_and_self_stop() -> Result<(), Box<dyn std::error::Error>> {
    let stopped = Arc::new(AtomicBool::new(false));
    let (handle, runner) = spawn_actor(CounterActor {
        value: 0,
        stopped: Arc::clone(&stopped),
        reclaimed: None,
    });

    handle.send(CounterMsg::Add(4))?;
    handle.send(CounterMsg::Add(6))?;
    let total = handle.ask(CounterMsg::Get).await?;
    assert_eq!(total, 10);

    let weak = handle.downgrade();
    assert!(weak.upgrade().is_some());

    handle.send(CounterMsg::Quit)?;
    runner.join().await?;
    assert!(stopped.load(Ordering::SeqCst));
    assert!(handle.is_closed());
    assert_eq!(handle.send(CounterMsg::Add(1)), Err(ActorError::Stopped));
    Ok(())
}

#[tokio::test]
async fn actor_stop_aborts_children_and_runs_on_stop() -> Result<(), Box<dyn std::error::Error>> {
    let stopped = Arc::new(AtomicBool::new(false));
    let (handle, runner) = spawn_actor(CounterActor {
        value: 0,
        stopped: Arc::clone(&stopped),
        reclaimed: None,
    });

    let (started_tx, started_rx) = oneshot::channel();
    handle.send(CounterMsg::SpawnChild(started_tx))?;
    assert_eq!(started_rx.await?, "started");

    runner.stop().await?;
    assert!(stopped.load(Ordering::SeqCst));
    assert!(handle.is_closed());
    Ok(())
}

#[tokio::test]
async fn actor_receives_memory_pressure_reclaim() -> Result<(), Box<dyn std::error::Error>> {
    let (pressure_tx, pressure_rx) = watch::channel(PressureLevel::None);
    let (reclaimed_tx, reclaimed_rx) = oneshot::channel();
    let (handle, runner) = spawn_actor_with_pressure(
        CounterActor {
            value: 0,
            stopped: Arc::new(AtomicBool::new(false)),
            reclaimed: Some(reclaimed_tx),
        },
        pressure_rx,
    );

    pressure_tx.send(PressureLevel::High)?;
    let observed = reclaimed_rx.await?;
    assert_eq!(observed, PressureLevel::High);

    runner.stop().await?;
    assert!(handle.is_closed());
    Ok(())
}

#[tokio::test]
async fn ask_returns_reply_dropped_when_actor_ignores_reply()
-> Result<(), Box<dyn std::error::Error>> {
    let (handle, runner) = spawn_actor(CounterActor {
        value: 0,
        stopped: Arc::new(AtomicBool::new(false)),
        reclaimed: None,
    });

    assert_eq!(
        handle.ask(CounterMsg::Ignore).await,
        Err(ActorError::ReplyDropped)
    );
    runner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn ask_queued_behind_stop_reports_stopped() -> Result<(), Box<dyn std::error::Error>> {
    let (handle, runner) = spawn_actor(CounterActor {
        value: 0,
        stopped: Arc::new(AtomicBool::new(false)),
        reclaimed: None,
    });

    handle.send(CounterMsg::Quit)?;
    let result = handle.ask(CounterMsg::Get).await;
    assert_eq!(result, Err(ActorError::Stopped));
    runner.join().await?;
    Ok(())
}

#[tokio::test]
async fn join_children_waits_for_spawned_child_completion() -> Result<(), Box<dyn std::error::Error>>
{
    let (handle, runner) = spawn_actor(CounterActor {
        value: 0,
        stopped: Arc::new(AtomicBool::new(false)),
        reclaimed: None,
    });

    let completed = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&completed);
    handle
        .ask(|reply| CounterMsg::SpawnAndJoinChild(flag, reply))
        .await?;
    assert!(completed.load(Ordering::SeqCst));

    runner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn latest_keeps_newest_value_and_notifies_subscribers()
-> Result<(), Box<dyn std::error::Error>> {
    let slot = Latest::new(1_u32);
    assert_eq!(slot.latest(), 1);

    let mut sub = slot.subscribe();
    slot.publish(2);
    slot.publish(3);
    assert_eq!(slot.latest(), 3);

    sub.changed().await?;
    assert_eq!(*sub.borrow_and_update(), 3);
    Ok(())
}

#[test]
fn lock_helpers_mutate_guarded_value() {
    let value = Mutex::new(10_u32);
    *lock_unpoison(&value) += 5;
    let total = with_locked(&value, |guard| {
        *guard += 7;
        *guard
    });
    assert_eq!(total, 22);
}
