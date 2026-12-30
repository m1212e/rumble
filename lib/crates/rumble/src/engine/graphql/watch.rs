//! What a query subscription depends on, and which changes concern it.

use std::collections::HashSet;
use std::sync::Arc;

use async_graphql::{SelectionField, Value as Gql};
use toasty_core::schema::app::ModelId;
use toasty_core::stmt::{Expr, Value};

use crate::engine::loader::{Related, Row, key_text, response_name};
use crate::engine::meta::{Meta, RelationMeta};
use crate::engine::pubsub::{Change, ChangeKind};
use crate::engine::{filter, where_input};

/// Rows by model and key (see [`key_text`]).
pub(crate) type Rows = HashSet<(ModelId, String)>;

/// What a query subscription reads.
#[derive(Default)]
pub(super) struct Watch {
    /// Every model the selection reads.
    models: HashSet<ModelId>,

    /// Models read through a relation whose key is on the related rows
    /// (has many, has one), or limited to some rows: a new or updated row
    /// there may join.
    joinable: HashSet<ModelId>,

    /// Models read from an offset on, or whose pages lack the rows that
    /// application filters dropped: rows the result doesn't hold move them.
    paged: HashSet<ModelId>,

    /// Models whose rows decide what a client's filters match.
    filtered_by: HashSet<ModelId>,

    /// Models that rules, filters in code and host code read, as of the last
    /// run.
    pub used: HashSet<ModelId>,

    /// The model of a root list: whether a row enters is asked of the
    /// database (see `queries::may_enter`).
    pub list: Option<ModelId>,

    /// The row a single query asks for, even while it does not exist: its key,
    /// or `None` when that names several.
    pub single: Option<(ModelId, Option<String>)>,
}

impl Watch {
    pub fn new(meta: &Meta, model: ModelId, field: SelectionField<'_>) -> Self {
        let mut watch = Self::default();
        watch.read(meta, model, field);
        watch
    }

    fn read(&mut self, meta: &Meta, model: ModelId, field: SelectionField<'_>) {
        self.models.insert(model);
        self.read_arguments(meta, model, field);

        for child in field.selection_set() {
            if let Some(relation) = meta.model(model).relation(child.name()) {
                if !points_at_key(meta, relation) || relation.filter.is_some() {
                    self.joinable.insert(relation.target);
                }

                // which rows are related is written there
                self.filtered_by.extend(relation.junction.as_ref().map(|junction| junction.model));

                if let Some(filter) = &relation.filter {
                    filter::models_read(meta, relation.target, filter, &mut self.filtered_by);
                }

                self.read(meta, relation.target, child);
            }
        }
    }

    fn read_arguments(&mut self, meta: &Meta, model: ModelId, field: SelectionField<'_>) {
        // wrong arguments fail the run
        for (name, value) in field.arguments().unwrap_or_default() {
            match (name.as_str(), value) {
                ("where", value) => where_input::related_models(meta, model, &value, &mut self.filtered_by),
                ("offset", Gql::Number(n)) if n.as_i64().is_some_and(|n| n > 0) => {
                    self.paged.insert(model);
                }
                _ => {}
            }
        }
    }

    /// Notes the lists whose rows go through application filters.
    pub fn note_filtered(&mut self, is_filtered: impl Fn(ModelId) -> bool) {
        let lists = self.joinable.iter().copied().chain(self.list);
        self.paged.extend(lists.filter(|model| is_filtered(*model)));
    }

    /// Whether the rules of `model` can change the result. They can't when it
    /// is only read through keys of other rows, and none of them points at one:
    /// a row that starts to is a change of that row.
    pub fn minds_rules_of(&self, held: &Rows, model: ModelId) -> bool {
        let only_by_key = self.models.contains(&model)
            && self.list != Some(model)
            && self.single.as_ref().is_none_or(|(single, _)| *single != model)
            && ![&self.joinable, &self.filtered_by, &self.used].iter().any(|models| models.contains(&model));

        !only_by_key || held.iter().any(|(held, _)| *held == model)
    }

    pub fn verdict(&self, held: &Rows, change: &Change, model: ModelId) -> Verdict {
        if self.filtered_by.contains(&model) || self.used.contains(&model) {
            return Verdict::Run("a filter, a rule or host code reads the model");
        }

        if !self.models.contains(&model) {
            return Verdict::Skip;
        }

        let Some((kind, keys)) = &change.rows else { return Verdict::Run("rows unknown") };
        if keys.iter().any(|k| held.contains(&(model, k.clone()))) {
            return Verdict::Run("holds a changed row");
        }

        if self.paged.contains(&model) && *kind != ChangeKind::Insert {
            return Verdict::Run("the row may have had a place in or before the page");
        }

        if *kind == ChangeKind::Delete {
            return Verdict::Skip;
        }

        if self.joinable.contains(&model) {
            return Verdict::Run("reaches the model through a relation");
        }

        if self.single.as_ref().is_some_and(|(m, k)| *m == model && k.as_ref().is_none_or(|k| keys.contains(k))) {
            return Verdict::Run("concerns the row it reads");
        }

        if self.list == Some(model) {
            return Verdict::Ask(keys.clone());
        }

        Verdict::Skip
    }
}

/// What to do about a change.
pub(super) enum Verdict {
    Skip,

    /// Run, for this reason.
    Run(&'static str),

    /// Run if one of these rows now passes the list's filter.
    Ask(Vec<String>),
}

/// Whether the related row is the one whose primary key a row names.
fn points_at_key(meta: &Meta, relation: &RelationMeta) -> bool {
    let key = &meta.model(relation.target).primary_key;
    relation.junction.is_none()
        && relation.target_fields.len() == key.len()
        && key.iter().all(|field| relation.target_fields.contains(field))
}

/// Adds the rows a result of `field` holds, and those it names but did not
/// find: they may come to exist, or to be visible.
pub(super) fn held(meta: &Meta, rows: &[Arc<Row>], field: SelectionField<'_>, into: &mut Rows) {
    for row in rows {
        let m = meta.model(row.model);
        into.insert((row.model, key_text(&row.key(&m.primary_key))));

        for child in field.selection_set() {
            match row.related.get(response_name(&child)) {
                Some(Related::One(Some(r))) => held(meta, std::slice::from_ref(r), child, into),
                Some(Related::Many(rs)) => held(meta, rs, child, into),
                Some(Related::One(None)) => into.extend(m.relation(child.name()).and_then(|r| missing(meta, row, r))),
                None => {}
            }
        }
    }
}

/// The row that `row` points at with its foreign key.
fn missing(meta: &Meta, row: &Row, relation: &RelationMeta) -> Option<(ModelId, String)> {
    if !points_at_key(meta, relation) {
        return None;
    }

    let source = |field: &usize| {
        let at = relation.target_fields.iter().position(|target| target == field)?;
        Some(row.values[relation.source_fields[at]].clone()).filter(|value| *value != Value::Null)
    };

    let key = meta.model(relation.target).primary_key.iter().map(source).collect::<Option<Vec<_>>>()?;
    Some((relation.target, key_text(&key)))
}

/// The models a read of `model` goes to: through the relations selected, and
/// for the filters of the client and of code.
pub(crate) fn models_read(
    meta: &Meta,
    model: ModelId,
    filter: Option<&Expr>,
    selection: Option<&SelectionField<'_>>,
) -> HashSet<ModelId> {
    let mut models = HashSet::from([model]);
    if let Some(filter) = filter {
        filter::models_read(meta, model, filter, &mut models);
    }

    if let Some(selection) = selection {
        let watch = Watch::new(meta, model, *selection);
        models.extend(watch.models);
        models.extend(watch.filtered_by);
    }

    models
}

#[cfg(test)]
mod tests {
    use super::*;

    const USERS: ModelId = ModelId(0);
    const POSTS: ModelId = ModelId(1);
    const ORGS: ModelId = ModelId(2);
    const COMMENTS: ModelId = ModelId(3);

    fn change(kind: ChangeKind, keys: &[&str]) -> Change {
        Change { model: String::new(), rows: Some((kind, keys.iter().map(|k| k.to_string()).collect())) }
    }

    fn rows(rows: &[(ModelId, &str)]) -> Rows {
        rows.iter().map(|(model, key)| (*model, key.to_string())).collect()
    }

    fn name(v: Verdict) -> &'static str {
        match v {
            Verdict::Skip => "skip",
            Verdict::Run(_) => "run",
            Verdict::Ask(_) => "ask",
        }
    }

    /// `users { posts { … } org { … } }`
    fn list() -> Watch {
        Watch { models: [USERS, POSTS, ORGS].into(), joinable: [POSTS].into(), list: Some(USERS), ..Default::default() }
    }

    #[test]
    fn a_list_with_relations() {
        let (watch, held) = (list(), rows(&[(USERS, "u1"), (POSTS, "p1"), (ORGS, "o1")]));
        let v = |model, c: Change| name(watch.verdict(&held, &c, model));

        assert_eq!(v(USERS, Change::any("")), "run");
        assert_eq!(v(COMMENTS, Change::any("")), "skip");
        assert_eq!(v(USERS, change(ChangeKind::Update, &["u1"])), "run");
        assert_eq!(v(USERS, change(ChangeKind::Delete, &["u2"])), "skip");
        assert_eq!(v(USERS, change(ChangeKind::Update, &["u2"])), "ask");
        assert_eq!(v(USERS, change(ChangeKind::Insert, &["u3"])), "ask");
        // a post can join a held user through its foreign key
        assert_eq!(v(POSTS, change(ChangeKind::Insert, &["p9"])), "run");
        assert_eq!(v(POSTS, change(ChangeKind::Delete, &["p9"])), "skip");
        // a belongs-to target only changes through the held row pointing at it
        assert_eq!(v(ORGS, change(ChangeKind::Update, &["o2"])), "skip");
        assert_eq!(v(ORGS, change(ChangeKind::Update, &["o1"])), "run");
    }

    #[test]
    fn rows_before_a_page() {
        let watch = Watch { paged: [USERS, POSTS].into(), ..list() };
        let v = |model, kind| name(watch.verdict(&rows(&[(USERS, "u5")]), &change(kind, &["x"]), model));

        assert_eq!(v(USERS, ChangeKind::Delete), "run");
        assert_eq!(v(USERS, ChangeKind::Update), "run");
        assert_eq!(v(USERS, ChangeKind::Insert), "ask", "the database knows whether a new row belongs to the list");
        assert_eq!(v(POSTS, ChangeKind::Delete), "run");
        assert_eq!(v(ORGS, ChangeKind::Delete), "skip");
    }

    /// A dropped row has a place in the page, which another may take.
    #[test]
    fn rows_that_application_filters_dropped() {
        let v = |filtered: ModelId, model| {
            let mut watch = list();
            watch.note_filtered(|model| model == filtered);
            name(watch.verdict(&rows(&[(USERS, "u1")]), &change(ChangeKind::Delete, &["x"]), model))
        };

        assert_eq!((v(USERS, USERS), v(USERS, POSTS)), ("run", "skip"));
        assert_eq!((v(POSTS, USERS), v(POSTS, POSTS)), ("skip", "run"));
        assert_eq!(v(ORGS, ORGS), "skip", "one row, not a page");
    }

    #[test]
    fn rows_that_filters_and_rules_read() {
        let watch = Watch { filtered_by: [COMMENTS].into(), used: [ORGS].into(), ..list() };
        for model in [COMMENTS, ORGS] {
            for kind in [ChangeKind::Insert, ChangeKind::Update, ChangeKind::Delete] {
                assert_eq!(name(watch.verdict(&Rows::new(), &change(kind, &["x"]), model)), "run");
            }
        }
    }

    #[test]
    fn rules_of_models_without_rows() {
        let watch = Watch { filtered_by: [COMMENTS].into(), ..list() };
        let minds = |held: &[(ModelId, &str)]| {
            [USERS, POSTS, COMMENTS, ORGS].map(|model| watch.minds_rules_of(&rows(held), model))
        };

        assert_eq!(minds(&[(USERS, "u1")]), [true, true, true, false], "no user is in an org");
        assert_eq!(minds(&[(USERS, "u1"), (ORGS, "o1")]), [true; 4]);
    }

    #[test]
    fn a_row_that_does_not_exist_yet() {
        let watch = Watch { models: [USERS].into(), single: Some((USERS, Some("u5".into()))), ..Default::default() };
        let v = |key| name(watch.verdict(&Rows::new(), &change(ChangeKind::Insert, &[key]), USERS));
        assert_eq!((v("u5"), v("u6")), ("run", "skip"));
    }
}
