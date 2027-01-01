//! Describes the tables that were read as models: what their fields are called,
//! and which of them lead where.

use std::collections::{HashMap, HashSet};

use super::read::{Found, FoundColumn, Reference};
use super::tags::Tags;
use crate::engine::catalog::{
    CatalogBelongsTo, CatalogEnum, CatalogField, CatalogHasMany, CatalogModel, FixedModel, unsupported_type,
};
use crate::engine::graphql::{camel_case, is_name, upper_first};

/// A table that can be a model.
#[derive(Debug)]
pub(super) struct Table {
    /// Its name in the database.
    pub name: String,

    /// Its name in the API.
    pub model: String,
    pub fields: Vec<CatalogField>,

    /// The columns of each reference by the name of its field, also where this API
    /// lacks the table it leads to.
    pub references: HashMap<String, Vec<String>>,

    /// The columns of its primary key.
    key: Vec<String>,

    /// Names that no reference may get by itself: those that comments give, and
    /// those of references that lead to no table of this API. So no name depends
    /// on which tables an API has.
    reserved: HashSet<String>,
}

/// A reference, and how the API calls its field if a comment says so.
struct Lead {
    reference: Reference,
    called: Option<String>,
}

/// Where a reference leads, as a [`CatalogBelongsTo`] says it.
struct Target {
    model: String,
    fields: Vec<String>,

    /// Its place among the tables of this API, if it is one of them.
    place: Option<usize>,
}

/// What there is besides the tables of a small API.
pub(super) struct Around<'a> {
    /// The schema they are in.
    pub schema: &'a str,
    pub fixed: &'a [FixedModel],

    /// The name in the API of a table in the schema, whether this API has it or
    /// not.
    pub name_of: &'a dyn Fn(&str) -> Option<String>,
}

/// What is wrong with a table.
pub(super) struct Problem {
    /// Its name in the database.
    pub table: String,
    pub what: String,
}

/// The models for the tables that were `found`, and what is wrong with some of
/// them.
pub(super) fn tables(found: Vec<Found>, around: &Around<'_>) -> (Vec<Table>, Vec<Problem>) {
    let (mut tables, mut leads, mut problems) = (Vec::new(), Vec::new(), Vec::new());
    for found in found {
        let name = found.name.clone();
        let Some(model) = (around.name_of)(&name) else { continue };
        match Table::of(found, model, around.schema) {
            Ok((table, of_table)) => {
                leads.extend(of_table.into_iter().map(|lead| (tables.len(), lead)));
                tables.push(table);
            }
            Err(problem) => {
                let what = format!("\"{name}\" is left out: {problem}");
                problems.push(Problem { table: name, what });
            }
        }
    }

    // first those of every table: their names come before those of the ways back
    let mut back = Vec::new();
    for (from, lead) in leads {
        let target = around.target(&tables, &tables[from], &lead.reference).unwrap_or_else(|problem| {
            let table = tables[from].name.clone();
            problems.push(Problem { what: format!("\"{table}\": {problem}"), table });
            None
        });

        let place = target.as_ref().and_then(|target| target.place);
        let pair = tables[from].refer(&lead, &around.name(&lead.reference), target);
        if let (Some(pair), Some(place)) = (pair, place) {
            back.push((place, tables[from].model.clone(), pair));
        }
    }

    back.into_iter().for_each(|(target, source, pair)| tables[target].lead_back(source, pair));
    (tables, problems)
}

impl Around<'_> {
    /// What a field is called after the table that `reference` leads to.
    fn name(&self, reference: &Reference) -> String {
        let here = (reference.schema == self.schema).then(|| (self.name_of)(&reference.table)).flatten();
        here.unwrap_or_else(|| camel_case(&reference.table))
    }

    /// Where a reference of `from` leads; `None` when this API has no such table.
    fn target(&self, tables: &[Table], from: &Table, reference: &Reference) -> Result<Option<Target>, String> {
        let is_it = |table: &Table| reference.schema == self.schema && reference.table == table.name;
        if let Some(place) = tables.iter().position(is_it) {
            let table = &tables[place];
            let to = reference.leads_to(&table.key)?;
            if let (None, [column], [key]) = (&reference.to, &reference.from[..], &to[..]) {
                comparable(from.column(column), table.column(key))?;
            }

            let fields = to.iter().filter_map(|column| Some(table.column(column)?.name.clone())).collect();
            return Ok(Some(Target { model: table.model.clone(), fields, place: Some(place) }));
        }

        let qualified = format!("{}.{}", reference.schema, reference.table);
        let Some(fixed) = self.fixed.iter().find(|model| model.name == qualified) else { return Ok(None) };
        Ok(Some(Target { model: qualified, fields: reference.leads_to(&fixed.key)?, place: None }))
    }
}

impl Reference {
    /// The columns it leads to in a table with the primary key `key`.
    fn leads_to(&self, key: &[String]) -> Result<Vec<String>, String> {
        match (&self.to, key) {
            (Some(to), _) => Ok(to.clone()),
            (None, [key]) => Ok(vec![key.clone()]),
            (None, _) => Err(format!(
                "column \"{}\" references \"{}\", whose primary key has several columns; only a foreign key can",
                self.from[0], self.table
            )),
        }
    }
}

/// Nothing but a comment says that one column has the values of the other.
fn comparable(from: Option<&CatalogField>, to: Option<&CatalogField>) -> Result<(), String> {
    let (Some(from), Some(to)) = (from, to) else { return Ok(()) };
    let kind = |field: &CatalogField| match field.ty.as_deref().unwrap_or_default() {
        "smallint" | "integer" | "bigint" => "a whole number".to_owned(),
        "text" | "character varying" | "character" => "text".to_owned(),
        other => other.to_owned(),
    };

    if kind(from) == kind(to) {
        return Ok(());
    }

    let column = |field: &CatalogField| field.column.clone().unwrap_or_default();
    Err(format!("column \"{}\" is {}, but \"{}\" it references is {}", column(from), kind(from), column(to), kind(to)))
}

impl Table {
    pub fn described(&self, schema: &str) -> CatalogModel {
        CatalogModel {
            name: self.model.clone(),
            table: self.name.clone(),
            schema: Some(schema.to_owned()),
            fields: self.fields.clone(),
            relations: vec![],
        }
    }

    /// The fields of its columns and where they lead, or why there can't be a
    /// model.
    fn of(found: Found, model: String, schema: &str) -> Result<(Self, Vec<Lead>), String> {
        let mut leads: Vec<Lead> =
            found.references.into_iter().map(|reference| Lead { reference, called: None }).collect();
        let (mut fields, mut names, mut reserved) = (Vec::new(), HashSet::new(), HashSet::new());
        for column in found.columns {
            let called = column.names(&mut leads, schema)?;
            let name = match &called {
                Some(relation) => format!("{relation}Id"),
                None => column.name()?,
            };

            reserved.extend(called.clone());
            for name in [Some(name.clone()), called].into_iter().flatten() {
                if !is_name(&name) {
                    return Err(format!("the column \"{}\" has no name that GraphQL can have", column.name));
                }

                if !names.insert(name.clone()) {
                    return Err(format!("the column \"{}\" has the name `{name}` like another one", column.name));
                }
            }

            let leads = leads.iter().any(|lead| lead.reference.from.contains(&column.name));
            fields.push(CatalogField { leads, ..column.field(name, &found.key)? });
        }

        // of several references to one table, the first column has the short names:
        // one that is added later doesn't take them
        let place = |lead: &Lead| fields.iter().position(|field| field.column.as_ref() == lead.reference.from.first());
        leads.sort_by_key(place);

        Ok((Self { name: found.name, model, fields, references: HashMap::new(), key: found.key, reserved }, leads))
    }

    /// The field of a column, by its name in the database.
    fn column(&self, name: &str) -> Option<&CatalogField> {
        self.fields.iter().find(|field| field.column.as_deref() == Some(name))
    }

    fn has(&self, field: &str) -> bool {
        self.reserved.contains(field) || self.fields.iter().any(|f| f.name == field)
    }

    /// What the field is called that leads to the row a reference names:
    /// `author` for `author_id`. `target` is the name of the table there.
    fn reference_name(&self, Lead { reference, called }: &Lead, target: &str) -> Option<String> {
        if called.is_some() {
            return called.clone();
        }

        let stem = match &reference.from[..] {
            [column] => column.strip_suffix("_id").map(camel_case),
            _ => None,
        };

        let others = [target.to_owned(), format!("{}Row", camel_case(&reference.from[0]))];
        stem.into_iter().chain(others).find(|name| !self.has(name))
    }

    /// Adds the field for a reference, if this API has its `target`.
    fn refer(&mut self, lead: &Lead, target_name: &str, target: Option<Target>) -> Option<String> {
        let name = self.reference_name(lead, target_name)?;
        self.references.insert(name.clone(), lead.reference.from.clone());
        let Some(Target { model: target, fields: references, .. }) = target else {
            self.reserved.insert(name);
            return None;
        };

        let key = lead.reference.from.iter().filter_map(|column| Some(self.column(column)?.name.clone())).collect();
        self.fields.push(CatalogField {
            name: name.clone(),
            // the row may be hidden from the caller, or missing
            nullable: true,
            belongs_to: Some(CatalogBelongsTo { target, key, references }),
            ..Default::default()
        });

        Some(name)
    }

    /// Adds the field for the rows of `source` whose field `pair` leads here.
    fn lead_back(&mut self, source: String, pair: String) {
        if let Some(name) = back_names(&source, &pair).into_iter().find(|name| !self.has(name)) {
            let has_many = Some(CatalogHasMany { target: source, pair, required: false });
            self.fields.push(CatalogField { name, has_many, ..Default::default() });
        }
    }
}

/// What the way back of the reference `pair` of the table `source` may be called:
/// the second is for a table with several.
pub(super) fn back_names(source: &str, pair: &str) -> [String; 2] {
    [source.to_owned(), format!("{source}By{}", upper_first(pair))]
}

impl FoundColumn {
    /// Reads where its comment leads, and returns the name it gives the field that
    /// leads there.
    fn names(&self, leads: &mut Vec<Lead>, here: &str) -> Result<Option<String>, String> {
        let tags = self.tags()?;
        let has_key = leads.iter().any(|lead| lead.reference.from == [&*self.name]);
        if let Some((schema, table)) = tags.references {
            if has_key {
                return Err(format!("the column \"{}\" has a foreign key and `@references`", self.name));
            }

            let from = vec![self.name.clone()];
            let reference = Reference { schema: schema.unwrap_or_else(|| here.to_owned()), table, from, to: None };
            leads.push(Lead { reference, called: None });
        } else if !has_key {
            return Ok(None);
        }

        let own = leads.iter_mut().find(|lead| lead.reference.from == [&*self.name]);
        own.into_iter().for_each(|lead| lead.called = tags.name.clone());
        Ok(tags.name)
    }

    fn tags(&self) -> Result<Tags, String> {
        Tags::of(self.comment.as_deref()).map_err(|problem| format!("column \"{}\": {problem}", self.name))
    }

    /// Its own name in the API.
    fn name(&self) -> Result<String, String> {
        Ok(self.tags()?.name.unwrap_or_else(|| camel_case(&self.name)))
    }

    fn field(&self, name: String, key: &[String]) -> Result<CatalogField, String> {
        let values = self.values.clone().map(|values| CatalogEnum { name: String::new(), values });
        if let Some(e) = unsupported_type(&self.ty, values.as_ref()) {
            return Err(format!("column \"{}\": {}", self.name, e.message()));
        }

        Ok(CatalogField {
            name,
            column: Some(self.name.clone()),
            ty: Some(self.ty.clone()),
            enum_: values,
            nullable: self.nullable,
            primary_key: key.contains(&self.name),
            ..Default::default()
        })
    }
}
