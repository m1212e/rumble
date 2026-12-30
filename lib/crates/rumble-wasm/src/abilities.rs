//! `r.abilities.<table>`: the rules of who may do what.

use std::rc::Rc;
use std::sync::Arc;

use js_sys::{Array, Function, Map};
use rumble::engine::{Caller, FilterRows, Rule};
use send_wrapper::SendWrapper;
use wasm_bindgen::prelude::*;

use crate::call::{boxed, call_js, ctx_js};
use crate::errors::{err, js_error, setup_error};
use crate::setup::{Schema, Setup, Tables};
use crate::{grants, js};

/// The abilities of one table.
#[wasm_bindgen]
pub struct TableAbilities {
    pub(crate) setup: Setup,
    pub(crate) table: String,
    pub(crate) fields: JsValue,
}

#[wasm_bindgen]
impl TableAbilities {
    /// Allows actions on every row; `when` on the result limits the rule.
    pub fn allow(
        &self,
        #[wasm_bindgen(unchecked_param_type = "string | readonly string[]")] action: &JsValue,
    ) -> Result<AbilityRule, JsValue> {
        let table = &self.table;
        let mut b = self.setup.open(|| format!("abilities.{table}.allow()"))?;
        let id = b.model(table).map_err(err)?;
        let rule = b.abilities.allow(id, actions(action)?);
        if let Some(place) = caller_of("allow") {
            b.abilities.place(rule, &place);
        }

        Ok(AbilityRule { setup: self.setup.clone(), table: table.clone(), fields: self.fields.clone(), rule })
    }

    /// Filters rows after they are read, with the function given to `by`.
    pub fn filter(
        &self,
        #[wasm_bindgen(unchecked_param_type = "string | readonly string[]")] action: &JsValue,
    ) -> Result<RowFilter, JsValue> {
        self.setup.open(|| format!("abilities.{}.filter()", self.table))?;
        let actions = actions(action)?;
        let unfinished = Rc::new(self.table.clone());
        self.setup.shared.unfinished_filters.borrow_mut().push(unfinished.clone());
        Ok(RowFilter { setup: self.setup.clone(), unfinished, actions, prefetch: None })
    }

    /// Hides `columns`, or the whole table without them, from AI callers.
    #[wasm_bindgen(js_name = hideFromAI)]
    pub fn hide_from_ai(&self, columns: Option<Vec<String>>) -> Result<(), JsValue> {
        let mut b = self.setup.open(|| format!("abilities.{}.hideFromAI()", self.table))?;
        let id = b.model(&self.table).map_err(err)?;
        b.abilities.hide_from_ai(id, columns);
        Ok(())
    }
}

/// A rule `allow` registered.
#[wasm_bindgen]
pub struct AbilityRule {
    setup: Setup,
    table: String,
    fields: JsValue,
    rule: rumble::engine::RuleId,
}

#[wasm_bindgen]
impl AbilityRule {
    /// Restricts the rule. `condition` is a filter or `{ where, columns, limit }`,
    /// or `({ context, fields, isAI })` answering per request with one of them, `"allow"` or
    /// nothing (or a promise of it). A `where` function gets the fields too.
    pub fn when(&self, condition: JsValue) -> Result<(), JsValue> {
        let to = match condition.dyn_into::<Function>() {
            Ok(f) => self.dynamic(f),
            Err(condition) => Rule::Static(grants::grant(
                self.setup.shared.tables.schema(&*self.setup.meta()?),
                &self.table,
                &condition,
                &self.fields,
            )?),
        };

        let mut b = self.setup.open(|| format!("abilities.{}.allow().when()", self.table))?;
        b.abilities.set(self.rule, to);
        Ok(())
    }
}

impl AbilityRule {
    fn dynamic(&self, f: Function) -> Rule {
        let Tables { built, columns, .. } = &self.setup.shared.tables;
        let js = SendWrapper::new((f, self.fields.clone(), built.clone(), columns.clone()));
        let table = self.table.clone();

        Rule::Dynamic(Arc::new(move |caller: Caller| {
            let (js, table) = (js.clone(), table.clone());

            boxed(async move {
                let (f, fields, built, columns) = &*js;
                let params = params(&caller, [("fields", fields.clone())]);
                let answer = call_js(f, &Array::of1(&params)).await;
                let answer = answer.map_err(|e| js_error(grants::hidden_mistake("", e)))?;
                let meta = built.get().ok_or_else(|| rumble::engine::Error::new("the engine is not built yet"))?;
                grants::outcome(Schema { meta, columns }, &table, &answer, fields).map_err(js_error)
            })
        }))
    }
}

/// `filter(action)`, registered once `by` gets its function.
#[wasm_bindgen]
pub struct RowFilter {
    setup: Setup,

    /// The table; among the setup's `unfinished_filters` until `by` is called.
    unfinished: Rc<String>,

    actions: Vec<String>,
    prefetch: Option<Function>,
}

#[wasm_bindgen]
impl RowFilter {
    /// Loads what `by` gets as `prefetched`, with `prefetch({ context })`.
    pub fn prefetch(&self, prefetch: Function) -> RowFilter {
        RowFilter {
            setup: self.setup.clone(),
            unfinished: self.unfinished.clone(),
            actions: self.actions.clone(),
            prefetch: Some(prefetch),
        }
    }

    /// Keeps the rows `by({ context, isAI, entities, prefetched })` returns.
    pub fn by(&self, by: Function) -> Result<(), JsValue> {
        let table = &*self.unfinished;
        let mut b = self.setup.open(|| format!("abilities.{table}.filter()"))?;
        let id = b.model(table).map_err(err)?;
        self.setup.shared.unfinished_filters.borrow_mut().retain(|filter| !Rc::ptr_eq(filter, &self.unfinished));
        let functions = SendWrapper::new((self.prefetch.clone(), by, self.setup.shared.tables.columns.clone()));

        let filter = move |caller: Caller, rows: FilterRows| {
            let functions = functions.clone();

            boxed(async move {
                let (prefetch, by, columns) = &*functions;
                let rows = columns.rows(id, &*rows.rows).map_err(js_error)?;
                kept_rows(prefetch.as_ref(), by, &caller, rows).await.map_err(js_error)
            })
        };

        b.abilities.app_filter(id, self.actions.clone(), Arc::new(filter));
        Ok(())
    }
}

/// The one argument of rules, filters and guards: `{ context, isAI }` and
/// what `more` adds.
pub(crate) fn params<const N: usize>(caller: &Caller, more: [(&str, JsValue); N]) -> js_sys::Object {
    let caller = [("context", ctx_js(&caller.ctx)), ("isAI", caller.is_ai.into())];
    js::object(&caller.into_iter().chain(more).collect::<Vec<_>>())
}

/// Where the app's code calls `method` right now, as `/app/rules.ts:12:5`.
fn caller_of(method: &str) -> Option<String> {
    let stack = js::get(&js_sys::Error::new(""), "stack").ok()?.as_string()?;
    let mut frames = stack.lines().skip_while(|frame| !frame.contains(&format!("{method} (")));
    let frame = frames.nth(1)?.trim();
    let place = frame.rsplit_once('(').map_or(frame.trim_start_matches("at "), |(_, place)| place);
    Some(place.trim_end_matches(')').trim_start_matches("file://").into())
}

/// One action, or a list of them.
fn actions(action: &JsValue) -> Result<Vec<String>, JsValue> {
    let list = action.dyn_ref::<Array>().cloned().unwrap_or_else(|| Array::of1(action));

    list.iter()
        .map(|a| {
            a.as_string().ok_or_else(|| setup_error(format!("an action has to be a string, got {}", js::json_text(&a))))
        })
        .collect()
}

/// Runs an application filter: the indexes of the `entities` it keeps.
async fn kept_rows(
    prefetch: Option<&Function>,
    by: &Function,
    caller: &Caller,
    entities: Array,
) -> Result<Vec<usize>, JsValue> {
    let prefetched = match prefetch {
        Some(prefetch) => {
            let params = js::object(&[("context", ctx_js(&caller.ctx))]);
            call_js(prefetch, &Array::of1(&params)).await
        }
        None => Ok(JsValue::UNDEFINED),
    };

    // nothing to filter: a failing prefetch does not matter
    if entities.length() == 0 {
        return Ok(vec![]);
    }

    let indexes = Map::new();
    for (i, entity) in entities.iter().enumerate() {
        indexes.set(&entity, &JsValue::from_f64(i as f64));
    }

    let params = params(caller, [("entities", entities.into()), ("prefetched", prefetched?)]);

    let kept = call_js(by, &Array::of1(&params)).await?;
    let kept: Array = kept.dyn_into().map_err(|_| err("an ability's `by` has to return the list of rows to keep"))?;
    Ok(kept.iter().filter_map(|entity| indexes.get(&entity).as_f64()).map(|i| i as usize).collect())
}
