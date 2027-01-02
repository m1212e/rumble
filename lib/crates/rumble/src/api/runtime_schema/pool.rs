//! One set of connections for every engine of an instance.
//!
//! Each engine has a pool of Toasty's, and Toasty keeps its connections. With
//! hundreds of engines these would be thousands, so the connections Toasty gets
//! here are only borrowed ones: a real one is taken for a statement, or for a
//! transaction until it ends, and given back.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use toasty_core::driver::operation::Transaction as TxOp;
use toasty_core::driver::{Capability, ConnectContext, Connection, Driver, ExecResponse, Operation};
use toasty_core::schema::Schema;
use toasty_core::schema::db::{AppliedMigration, Migration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// How many connections there are, unless the driver allows fewer.
const MOST: usize = 16;

/// A driver whose connections share the real ones of another.
#[derive(Debug)]
pub(crate) struct Pooled<D>(Arc<Pool<D>>);

#[derive(Debug)]
struct Pool<D> {
    driver: D,
    free: Arc<Semaphore>,

    /// Open connections nobody uses. The last one given back goes first, so its
    /// prepared statements are used again.
    idle: Mutex<Vec<Box<dyn Connection>>>,
    most: usize,
}

impl<D> Clone for Pooled<D> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<D: Driver> Pooled<D> {
    pub fn new(driver: D) -> Self {
        let most = driver.max_connections().unwrap_or(MOST);
        Self(Arc::new(Pool { driver, free: Arc::new(Semaphore::new(most)), idle: Mutex::default(), most }))
    }
}

#[async_trait]
impl<D: Driver> Driver for Pooled<D> {
    fn url(&self) -> Cow<'_, str> {
        self.0.driver.url()
    }

    fn capability(&self) -> &'static Capability {
        self.0.driver.capability()
    }

    async fn connect(&self, cx: &ConnectContext) -> toasty_core::Result<Box<dyn Connection>> {
        Ok(Box::new(Borrowed { pool: self.0.clone(), context: cx.clone(), held: None }))
    }

    fn max_connections(&self) -> Option<usize> {
        Some(self.0.most)
    }

    async fn reset_db(&self) -> toasty_core::Result<()> {
        self.0.driver.reset_db().await
    }
}

/// A real connection, counted until it is dropped.
#[derive(Debug)]
struct Real {
    connection: Box<dyn Connection>,
    permit: OwnedSemaphorePermit,
}

impl<D: Driver> Pool<D> {
    async fn take(&self, context: &ConnectContext) -> toasty_core::Result<Real> {
        let permit = self.free.clone().acquire_owned().await.expect("nobody closes it");
        let idle = self.idle.lock().unwrap().pop();
        let connection = match idle {
            Some(connection) => connection,
            None => self.driver.connect(context).await?,
        };

        Ok(Real { connection, permit })
    }

    fn give_back(&self, real: Real) {
        if real.connection.is_valid() {
            self.idle.lock().unwrap().push(real.connection);
        }

        // only now: who waits for it finds the connection
        drop(real.permit);
    }

    /// Closes the idle connections after one was lost: the others most likely
    /// are as well.
    fn forget_idle(&self) {
        self.idle.lock().unwrap().clear();
    }
}

/// What Toasty takes for a connection.
#[derive(Debug)]
struct Borrowed<D> {
    pool: Arc<Pool<D>>,
    context: ConnectContext,

    /// The real one, while a transaction is open on it.
    held: Option<Real>,
}

#[async_trait]
impl<D: Driver> Connection for Borrowed<D> {
    async fn exec(&mut self, schema: &Arc<Schema>, op: Operation) -> toasty_core::Result<ExecResponse> {
        let starts = matches!(op, Operation::Transaction(TxOp::Start { .. }));
        let ends = matches!(op, Operation::Transaction(TxOp::Commit | TxOp::Rollback));
        if let Some(real) = &mut self.held {
            let result = real.connection.exec(schema, op).await;
            let is_lost = result.as_ref().is_err_and(toasty_core::Error::is_connection_lost);
            if let Some(real) = self.held.take_if(|_| ends || is_lost) {
                // one that could not end its transaction is closed, which ends it
                match &result {
                    Ok(_) => self.pool.give_back(real),
                    Err(_) => drop(real),
                }
            }

            return result;
        }

        // dropped with the future, when nobody waits for the statement any more
        let mut real = self.pool.take(&self.context).await?;
        let result = real.connection.exec(schema, op).await;
        match &result {
            Err(e) if e.is_connection_lost() => self.pool.forget_idle(),
            Ok(_) if starts => self.held = Some(real),
            _ => self.pool.give_back(real),
        }

        result
    }

    async fn push_schema(&mut self, schema: &Schema) -> toasty_core::Result<()> {
        let mut real = self.pool.take(&self.context).await?;
        real.connection.push_schema(schema).await
    }

    async fn applied_migrations(&mut self) -> toasty_core::Result<Vec<AppliedMigration>> {
        let mut real = self.pool.take(&self.context).await?;
        real.connection.applied_migrations().await
    }

    async fn apply_migration(&mut self, id: u64, name: &str, migration: &Migration) -> toasty_core::Result<()> {
        let mut real = self.pool.take(&self.context).await?;
        real.connection.apply_migration(id, name, migration).await
    }
}
