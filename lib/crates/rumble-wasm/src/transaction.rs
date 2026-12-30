//! Transactions of the host, which `transaction.ts` opens and ends.

use std::rc::Rc;

use js_sys::Promise;
use wasm_bindgen::prelude::*;

use crate::errors::{err, rumble_err};
use crate::runtime;
use crate::setup::Shared;
use crate::tools::Session;

/// See `Session.slot`.
#[wasm_bindgen]
pub struct Slot {
    _slot: rumble::engine::Slot,
}

impl Slot {
    pub(crate) fn new(slot: rumble::engine::Slot) -> Self {
        Self { _slot: slot }
    }
}

/// A transaction the host opened, joined by the engine.
#[wasm_bindgen]
pub struct Transaction {
    /// Until the host committed.
    open: Option<Rc<rumble::engine::Transaction>>,
    shared: Rc<Shared>,
}

impl Transaction {
    pub(crate) fn new(transaction: rumble::engine::Transaction, shared: Rc<Shared>) -> Self {
        Self { open: Some(Rc::new(transaction)), shared }
    }
}

#[wasm_bindgen]
impl Transaction {
    /// The caller's session inside the transaction.
    pub fn session(&self) -> Result<Session, JsValue> {
        let tx = self.open.as_ref().ok_or_else(|| err("the transaction is over"))?;
        Ok(Session { session: tx.session().clone(), shared: self.shared.clone() })
    }

    /// Before the host commits (`keep`) or rolls back: waits for a write that
    /// runs, and refuses further reads and writes. Rejects when the
    /// transaction can't be committed.
    pub fn close(&self, keep: bool) -> Promise {
        let tx = self.open.clone();

        runtime::spawn(async move {
            if let Some(tx) = tx {
                tx.close(keep).await.map_err(rumble_err)?;
            }

            Ok(JsValue::UNDEFINED)
        })
    }

    /// The host committed: announce the writes to query subscriptions.
    pub fn committed(&mut self) -> Promise {
        let tx = self.open.take();

        runtime::spawn(async move {
            // closed before, so nothing else holds it
            if let Some(tx) = tx.and_then(Rc::into_inner) {
                tx.commit().await.map_err(rumble_err)?;
            }

            Ok(JsValue::UNDEFINED)
        })
    }
}
