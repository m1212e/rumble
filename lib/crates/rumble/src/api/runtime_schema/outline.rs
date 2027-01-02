//! Leaves out of a small API what its requests don't name: with all the models
//! of an app, each would take megabytes.

use std::collections::{BTreeSet, HashSet, VecDeque};

use toasty_core::schema::app::ModelId;

use super::names::Names;
use crate::engine::graphql::{count_name, exposed_relations, query_names};
use crate::engine::{Builder, CustomField, Error, Meta, Output, SchemaConfig};

/// What a request can need of the app's own API.
pub(super) struct Outline {
    /// The fields of its models and its own ones.
    fields: HashSet<String>,

    /// The models that clients can read.
    objects: HashSet<ModelId>,
}

impl Outline {
    pub fn of(builder: &Builder) -> Result<Self, Error> {
        let (meta, schema) = (builder.meta(), &builder.schema);
        let relations = exposed_relations(meta, &schema.objects).map(|(_, relation)| relation.name.clone());
        let mut names: HashSet<String> = relations.collect();
        for query in &schema.queries {
            let (list, single) = query_names(meta, query)?;
            names.extend([list, single]);
        }

        names.extend(schema.counts.iter().map(|count| count_name(meta, count)));
        let own = schema.query_fields.iter().chain(&schema.mutation_fields);
        names.extend(own.chain(schema.objects.iter().flat_map(|object| &object.fields)).map(|f| f.name.clone()));
        names.extend(schema.subscription_fields.iter().map(|field| field.name.clone()));
        Ok(Self { fields: names, objects: schema.objects.iter().map(|object| object.model).collect() })
    }

    /// Whether clients can read this model of the app.
    pub fn has_object(&self, model: ModelId) -> bool {
        self.objects.contains(&model)
    }

    /// Whether the app has a field of this name.
    pub fn has_field(&self, name: &str) -> bool {
        self.fields.contains(name)
    }

    /// The names of them in a request.
    pub fn named(&self, names: &Names) -> BTreeSet<String> {
        names.all.iter().filter(|name| self.fields.contains(*name)).cloned().collect()
    }
}

/// Keeps the tables made at runtime, the fields with these `names`, and the
/// objects they lead to. Also what rows show that is not named, `levels` of relations
/// deep.
pub(super) fn keep(
    schema: &mut SchemaConfig,
    meta: &Meta,
    tables: &HashSet<ModelId>,
    names: &BTreeSet<String>,
    levels: usize,
) {
    let is_named = |name: &String| names.contains(name);
    let stays = |model: &ModelId| tables.contains(model);
    schema.queries.retain(|query| {
        stays(&query.model) || query_names(meta, query).is_ok_and(|(list, one)| is_named(&list) || is_named(&one))
    });
    schema.counts.retain(|count| stays(&count.model) || is_named(&count_name(meta, count)));
    schema.query_fields.retain(|field| is_named(&field.name));
    schema.mutation_fields.retain(|field| is_named(&field.name));
    schema.subscription_fields.retain(|field| is_named(&field.name));
    if levels == 0 {
        schema.objects.iter_mut().for_each(|object| object.fields.retain(|field| is_named(&field.name)));
    }

    let own = schema.query_fields.iter().chain(&schema.mutation_fields).filter_map(leads_to);
    let events = schema.subscription_fields.iter().filter_map(|field| model_of(&field.output));
    let roots = tables.iter().copied().chain(own).chain(events).chain(schema.queries.iter().map(|query| query.model));
    let mut waiting: VecDeque<(ModelId, usize)> = roots.map(|model| (model, 0)).collect();

    // the nearest come first, so each is seen with as many levels left as it can have
    let mut kept = HashSet::new();
    while let Some((model, level)) = waiting.pop_front() {
        if kept.insert(model) {
            let relations = meta.model(model).relations.iter();
            let relations = relations.filter(|relation| level < levels || is_named(&relation.name));
            let fields = schema.objects.iter().filter(|object| object.model == model).flat_map(|o| &o.fields);
            let there = relations.map(|relation| relation.target).chain(fields.filter_map(leads_to));
            waiting.extend(there.map(|model| (model, level + 1)));
        }
    }

    schema.objects.retain(|object| kept.contains(&object.model));
}

fn leads_to(field: &CustomField) -> Option<ModelId> {
    model_of(&field.output)
}

pub(super) fn model_of(output: &Output) -> Option<ModelId> {
    match output {
        Output::Model { model, .. } => Some(*model),
        Output::Type(_) => None,
    }
}
