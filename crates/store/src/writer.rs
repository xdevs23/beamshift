// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use rusqlite::Connection;
use tokio::sync::oneshot;
use tracing::{debug, error};

use crate::StoreError;

type WriterJob = Box<dyn FnOnce(&mut Connection) + Send>;

#[derive(Debug)]
pub enum WriterError {
    SpawnThread {
        source: io::Error,
    },
    InstallHook {
        hook: &'static str,
        source: rusqlite::Error,
    },
    Stopped,
}

impl fmt::Display for WriterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpawnThread { .. } => {
                write!(formatter, "failed to start the SQLite writer thread")
            }
            Self::InstallHook { hook, .. } => write!(formatter, "failed to install SQLite {hook}"),
            Self::Stopped => write!(
                formatter,
                "the SQLite writer stopped before completing the operation"
            ),
        }
    }
}

impl Error for WriterError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::SpawnThread { source } => Some(source),
            Self::InstallHook { source, .. } => Some(source),
            Self::Stopped => None,
        }
    }
}

const WRITER_THREAD_NAME: &str = "beamshift-sqlite-writer";

pub struct SqliteWriter {
    jobs: Option<mpsc::Sender<WriterJob>>,
    thread: Option<JoinHandle<()>>,
}

impl SqliteWriter {
    pub fn spawn(connection: Connection) -> Result<Self, StoreError> {
        let (jobs, inbox) = mpsc::channel::<WriterJob>();
        let thread = thread::Builder::new()
            .name(WRITER_THREAD_NAME.into())
            .spawn(move || serve_jobs(connection, &inbox))
            .map_err(|source| WriterError::SpawnThread { source })?;
        Ok(Self {
            jobs: Some(jobs),
            thread: Some(thread),
        })
    }

    pub fn run_blocking<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        F: FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        let (reply, response) = mpsc::sync_channel(1);
        self.submit(Box::new(move |connection| {
            let result = work(connection);
            log_sqlite_failure(&result);
            if reply.send(result).is_err() {
                debug!("caller of a blocking SQLite job stopped waiting");
            }
        }))?;
        response.recv().map_err(|_| WriterError::Stopped)?
    }

    pub async fn run_async<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        F: FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        let (reply, response) = oneshot::channel();
        self.submit(Box::new(move |connection| {
            let result = work(connection);
            log_sqlite_failure(&result);
            if reply.send(result).is_err() {
                debug!("caller of an async SQLite job stopped waiting");
            }
        }))?;
        response.await.map_err(|_| WriterError::Stopped)?
    }

    fn submit(&self, job: WriterJob) -> Result<(), StoreError> {
        self.jobs
            .as_ref()
            .ok_or(WriterError::Stopped)?
            .send(job)
            .map_err(|_| WriterError::Stopped.into())
    }
}

impl Drop for SqliteWriter {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            error!("SQLite writer thread ended with a panic");
        }
    }
}

pub(crate) fn log_sqlite_store_error(err: &StoreError) {
    match err {
        StoreError::OpenDatabase { path, source } => {
            error!(
                path = %path.display(),
                sqlite_error = %source,
                "SQLite database open failed"
            );
        }
        StoreError::ConfigurePragma { pragma, source } => {
            error!(
                pragma,
                sqlite_error = %source,
                "SQLite pragma configuration failed"
            );
        }
        StoreError::Migration {
            version,
            name,
            source,
        } => {
            error!(
                version,
                name,
                sqlite_error = %source,
                "SQLite migration failed"
            );
        }
        StoreError::Query { operation, source } => {
            error!(operation, sqlite_error = %source, "SQLite query failed");
        }
        StoreError::BeginTransaction { source } => {
            error!(sqlite_error = %source, "SQLite begin transaction failed");
        }
        StoreError::CommitTransaction { source } => {
            error!(sqlite_error = %source, "SQLite commit transaction failed");
        }
        _ => {}
    }
}

fn log_sqlite_failure<T>(result: &Result<T, StoreError>) {
    if let Err(err) = result {
        log_sqlite_store_error(err);
    }
}

fn serve_jobs(mut connection: Connection, inbox: &mpsc::Receiver<WriterJob>) {
    for job in inbox {
        if panic::catch_unwind(AssertUnwindSafe(|| job(&mut connection))).is_err() {
            error!("SQLite writer job panicked; its caller receives ActorStopped");
        }
    }
}
