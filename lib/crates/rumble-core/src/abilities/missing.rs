//! Finds the tables of the API that nobody may read, because no rule allows
//! it: they look empty, and nothing else tells why.

use std::collections::BTreeSet;

use toasty_core::schema::app::ModelId;

use super::Compiled;
use crate::SchemaConfig;
use crate::meta::Meta;

/// A warning for each table and action that the API reads by without a rule.
pub(crate) fn warnings(meta: &Meta, schema: &SchemaConfig, read_action: &str, rules: &Compiled) -> Vec<String> {
    let mut missing = BTreeSet::new();
    for (model, action) in reads(meta, schema, read_action) {
        if !rules.access.contains_key(&(model, action.to_string())) {
            missing.insert((&*meta.model(model).name, action));
        }
    }

    let warning = |(table, action)| {
        format!(
            "no ability allows \"{action}\" on `{table}`, so nobody gets any of its rows. \
             Allow it, or ignore this if you mean it."
        )
    };

    missing.into_iter().map(warning).collect()
}

/// The tables the API reads, and the actions it checks for that.
fn reads<'a>(meta: &'a Meta, schema: &'a SchemaConfig, read_action: &'a str) -> Vec<(ModelId, &'a str)> {
    let or_read = |action: &'a Option<String>| action.as_deref().unwrap_or(read_action);
    let mut reads = Vec::new();
    for query in &schema.queries {
        reads.push((query.model, or_read(&query.list_action)));
        reads.push((query.model, or_read(&query.read_action)));
    }

    reads.extend(schema.counts.iter().map(|count| (count.model, or_read(&count.list_action))));

    // the others show through relations and in the results of custom fields
    let is_object = |model: ModelId| schema.objects.iter().any(|object| object.model == model);
    for object in &schema.objects {
        if !reads.iter().any(|(model, _)| *model == object.model) {
            reads.push((object.model, read_action));
        }

        let relations = meta.model(object.model).relations.iter().filter(|relation| is_object(relation.target));
        reads.extend(relations.filter_map(|relation| Some((relation.junction.as_ref()?.model, read_action))));
    }

    reads
}
