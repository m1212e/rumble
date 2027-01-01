//! Notices that tables changed.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::Notify;

use crate::api::PubSubBackend;
use crate::api::instance::Shared;
use crate::pubsub::PostgresPubSub;

/// The tables somebody said have changed.
#[derive(Default)]
struct Told {
    what: Mutex<What>,
    woken: Notify,
}

#[derive(Default)]
struct What {
    names: Vec<String>,

    /// Any table may have.
    all: bool,
}

impl Told {
    fn add(&self, name: &str) {
        let mut what = self.what.lock().unwrap();
        match name.trim() {
            "" => what.all = true,
            name => what.names.push(name.to_owned()),
        }

        self.woken.notify_one();
    }
}

/// Looks for changes until the instance is gone.
pub(crate) async fn watch(live: Weak<Shared>) {
    let Some(schema) = live.upgrade().and_then(|live| Some(live.runtime()?.schema.clone())) else { return };
    let told = Arc::new(Told::default());
    if let Some(url) = schema.listen {
        tokio::spawn(listen(url, told.clone(), live.clone()));
    }

    loop {
        let wait = async {
            match schema.every {
                Some(every) => tokio::time::sleep(every).await,
                None => std::future::pending().await,
            }
        };

        let what = tokio::select! {
            () = wait => What { all: true, ..Default::default() },
            () = told.woken.notified() => std::mem::take(&mut *told.what.lock().unwrap()),
        };

        let Some(live) = live.upgrade() else { return };
        let Some(runtime) = live.runtime() else { return };
        let names = (!what.all).then_some(&what.names[..]);
        if let Err(e) = runtime.refresh(names).await {
            tracing::error!(error = %e, "the changed tables could not be read");
        }
    }
}

async fn listen(url: String, told: Arc<Told>, live: Weak<Shared>) {
    while live.strong_count() > 0 {
        let heard = told.clone();
        let listening = async {
            let postgres = PostgresPubSub::connect(&url).await?.channel("rumble_schema");
            let ended = postgres.subscribe(Arc::new(move |name| heard.add(name))).await?;
            // some may have changed before it listened
            told.add("");
            ended.await
        };

        if let Err(e) = listening.await {
            tracing::error!(error = %e, "listening for changed tables failed");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}
