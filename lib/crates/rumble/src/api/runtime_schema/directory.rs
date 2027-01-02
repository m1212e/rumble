//! Which tables there are. Of each it keeps just enough to find those a request
//! needs and to notice that one changed: there may be a hundred thousand.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::Deserialize;

use super::condition::compares;
use super::grants::Granted;
use super::tags::Tags;
use super::taken::{SUFFIXES, Taken};
use crate::api::{Error, Json};
use crate::engine::graphql::{camel_case, is_internal, is_name, lower_first};
use crate::engine::text_rows;

/// The tables of the schema `$1` says; `{only}` is where a choice of names goes.
const LISTED: &str = "
    with tables as materialized (
        select c.oid, c.relname from pg_class c join pg_namespace n on n.oid = c.relnamespace
        where n.nspname = $1::jsonb->>'schema' and c.relkind in ('r', 'p') and not c.relispartition {only}),
    labels as materialized (
        select enumtypid, sum(hashtextextended(enumlabel || enumsortorder, 0)) as hash from pg_enum group by 1),
    columns as (
        select attrelid, sum(hashtextextended(
            concat_ws(',', attnum, attname, atttypid, attnotnull, labels.hash), 0))::text as hash
        from tables join pg_attribute on attrelid = tables.oid
        left join pg_type t on t.oid = atttypid
        left join labels on enumtypid = coalesce(nullif(typelem, 0), t.oid)
        where attnum > 0 and not attisdropped group by 1),
    keys as (
        select conrelid, bool_or(contype = 'p') as has_key,
            sum(hashtextextended(concat_ws(',', conname, conkey::text, confrelid, confkey::text), 0))::text as hash,
            jsonb_agg(jsonb_build_object(
                'schema', nspname, 'table', target.relname, 'column', attname, 'single', cardinality(conkey) = 1)
                order by conname) filter (where contype = 'f') as leads
        from tables join pg_constraint r on conrelid = tables.oid and contype in ('p', 'f')
        left join pg_class target on target.oid = confrelid
        left join pg_namespace tn on tn.oid = target.relnamespace
        left join pg_attribute a on a.attrelid = conrelid and a.attnum = conkey[1]
        group by 1),
    comments as (
        select objoid, max(description) filter (where objsubid = 0) as comment,
            sum(hashtextextended(concat_ws(',', objsubid, description), 0))::text as hash,
            jsonb_agg(jsonb_build_object('column', attname, 'comment', description)
                order by objsubid) filter (where objsubid > 0) as columns
        from tables join pg_description on objoid = tables.oid and classoid = 'pg_class'::regclass
        left join pg_attribute on attrelid = objoid and attnum = objsubid and objsubid > 0
        where description like '%@%' group by 1)
    select coalesce(jsonb_agg(jsonb_build_object(
        'name', relname, 'has_key', coalesce(has_key, false),
        'hash', concat_ws('/', columns.hash, keys.hash, comments.hash), 'references', coalesce(leads, '[]'),
        'comment', comment, 'columns', coalesce(comments.columns, '[]')) order by relname), '[]')::text
    from tables left join columns on attrelid = tables.oid left join keys on conrelid = tables.oid
    left join comments on objoid = tables.oid";

/// A table as Postgres tells of it.
#[derive(Debug, Deserialize)]
pub(super) struct Row {
    name: String,
    has_key: bool,

    /// Of its columns, key, references and comments: another one means that it
    /// changed.
    hash: String,
    references: Vec<Lead>,
    comment: Option<String>,

    /// The columns with a comment.
    columns: Vec<Commented>,
}

#[derive(Debug, Deserialize)]
struct Commented {
    column: String,
    comment: String,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Listed {
    /// Its name in the API.
    pub name: String,
    hash: String,
    references: Vec<Lead>,
}

/// A foreign key, or a comment that stands for one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Lead {
    schema: String,
    table: String,

    /// The first column of the key.
    column: String,

    /// It is the only one.
    single: bool,

    /// The name a comment gives it.
    #[serde(default)]
    called: Option<String>,

    /// It is a comment.
    #[serde(default)]
    is_comment: bool,
}

impl Lead {
    /// What the API may call the field that leads to `target`. Which of them
    /// depends on the columns.
    fn names(&self, target: &str) -> Vec<String> {
        if let Some(name) = &self.called {
            return vec![name.clone()];
        }

        let stem = self.column.strip_suffix("_id").filter(|_| self.single).map(camel_case);
        stem.into_iter().chain([target.to_owned(), format!("{}Row", camel_case(&self.column))]).collect()
    }
}

/// The tables by their names in the database.
#[derive(Default)]
pub(super) struct Directory {
    /// The Postgres schema they are in.
    schema: String,
    tables: HashMap<String, Listed>,

    /// These names by those in the API.
    names: HashMap<String, String>,

    /// What the app has, which none of them can have.
    taken: Taken,

    /// Those with a column that the API can't have, as they were when one was first
    /// needed. They are unknown until they change.
    unusable: HashSet<String>,
}

/// What a look at the tables found.
#[derive(Default)]
pub(super) struct Changes {
    /// The names of the tables that came, went or changed.
    pub tables: HashSet<String>,

    /// Why some are left out.
    pub skipped: Vec<String>,
}

/// What a request may need.
#[derive(Debug, Default)]
pub(super) struct Named {
    pub tables: BTreeSet<String>,

    /// The fields between them that it may name.
    pub fields: BTreeSet<String>,
}

/// Asks Postgres for the tables with these `names`, or for all.
pub(super) async fn read(db: &toasty::Db, schema: &str, names: Option<&[String]>) -> Result<Vec<Row>, Error> {
    let only = "and c.relname in (select jsonb_array_elements_text($1::jsonb->'names'))";
    let sql = LISTED.replace("{only}", if names.is_some() { only } else { "" });
    let asked = serde_json::json!({ "schema": schema, "names": names }).to_string();
    let text = text_rows::one_for(&mut db.clone(), &sql, &asked).await?;
    serde_json::from_str(&text).map_err(|e| Error::new(e.to_string()))
}

impl Row {
    /// What to keep of it, or why the API can't have it.
    fn listed(self, schema: &str) -> Result<Listed, String> {
        let tags = Tags::of(self.comment.as_deref())?;
        if tags.references.is_some() {
            return Err("the comment of a table can't have `@references`, only that of a column".into());
        }

        let name = match tags.name {
            Some(name) if lower_first(&name) != name => {
                return Err(format!(
                    "its name `{name}` has to begin with a small letter, as its type gets the large one"
                ));
            }
            Some(name) => name,
            // a field begins with a small letter
            None => lower_first(&camel_case(&self.name)),
        };

        if !is_name(&name) || is_internal(&name) {
            return Err("its name is none GraphQL can have".into());
        }

        if !self.has_key {
            return Err("it has no primary key".into());
        }

        let mut references = self.references;
        for Commented { column, comment } in &self.columns {
            let tags = Tags::of(Some(comment)).map_err(|problem| format!("column \"{column}\": {problem}"))?;
            let of_column = references.iter_mut().filter(|lead| lead.single && lead.column == *column);
            of_column.for_each(|lead| lead.called = tags.name.clone());
            references.extend(tags.references.map(|(other, table)| Lead {
                schema: other.unwrap_or_else(|| schema.to_owned()),
                table,
                column: column.clone(),
                single: true,
                called: tags.name,
                is_comment: true,
            }));
        }

        Ok(Listed { name, hash: self.hash, references })
    }
}

impl Directory {
    pub fn new(schema: &str, taken: Taken) -> Self {
        Self { schema: schema.to_owned(), taken, ..Default::default() }
    }

    /// Leaves out the tables whose names the app has, now that these are all known,
    /// and tells of each.
    pub fn leave_to_app(&mut self, taken: Taken) -> Vec<String> {
        self.taken = taken;
        let mut skipped = Vec::new();
        self.tables.retain(|table, Listed { name, .. }| {
            let owner = self.taken.by(name, |_| None);
            skipped.extend(owner.as_ref().map(|owner| taken_by(table, name, owner)));
            owner.is_none()
        });

        self.names.retain(|_, table| self.tables.contains_key(table));
        skipped
    }

    /// Forgets tables whose columns the API can't have.
    pub fn leave_out(&mut self, tables: Vec<String>) {
        for table in tables {
            if let Some(listed) = self.tables.get(&table) {
                self.names.remove(&listed.name);
                self.unusable.insert(table);
            }
        }
    }

    /// Who has the name `name` already, other than a table made at runtime.
    pub fn owner(&self, name: &str) -> Option<String> {
        self.taken.by(name, |_| None)
    }

    pub fn len(&self) -> usize {
        self.tables.len()
    }

    /// By its name in the database.
    pub fn get(&self, table: &str) -> Option<&Listed> {
        self.tables.get(table)
    }

    /// The name in the database of one by its name in the API.
    pub fn table(&self, name: &str) -> Option<&String> {
        self.names.get(name)
    }

    /// Puts what was `read` in place of what it knew of these `names`, or of all.
    pub fn update(&mut self, read: Vec<Row>, names: Option<&[String]>) -> Changes {
        let names: Option<HashSet<&String>> = names.map(|names| names.iter().collect());
        let is_asked = |table: &String| names.as_ref().is_none_or(|names| names.contains(table));
        let (found, skipped) = self.named_apart(read, is_asked);

        let gone = self.tables.keys().filter(|table| is_asked(table) && !found.contains_key(*table));
        let new = found.iter().filter(|(table, new)| self.tables.get(*table) != Some(new)).map(|(table, _)| table);
        let mut changes = Changes { tables: gone.chain(new).cloned().collect(), skipped };
        self.replace(&changes.tables, found);
        changes.skipped.extend(changes.tables.iter().flat_map(|table| self.lost_references(table)));
        changes
    }

    /// The tables that were `read`, each with a name of its own, and why others
    /// are left out.
    fn named_apart(
        &self,
        read: Vec<Row>,
        is_asked: impl Fn(&String) -> bool,
    ) -> (HashMap<String, Listed>, Vec<String>) {
        let mut skipped = Vec::new();
        let mut listed = Vec::with_capacity(read.len());
        for row in read {
            let table = row.name.clone();
            match row.listed(&self.schema) {
                Ok(one) => listed.push((table, one)),
                Err(problem) => skipped.push(left_out(&table, &problem)),
            }
        }

        // of two with the same name, the one that has it already keeps it
        listed.sort_by_key(|(table, listed)| self.names.get(&listed.name) != Some(table));
        let mut found = HashMap::with_capacity(listed.len());
        let mut owners: HashMap<String, String> = HashMap::with_capacity(listed.len());
        for (table, listed) in listed {
            let other = |name: &str| owners.get(name).or_else(|| self.names.get(name).filter(|table| !is_asked(table)));
            match self.taken.by(&listed.name, other) {
                Some(owner) => skipped.push(taken_by(&table, &listed.name, &owner)),
                None => {
                    owners.insert(listed.name.clone(), table.clone());
                    found.insert(table, listed);
                }
            }
        }

        (found, skipped)
    }

    fn replace(&mut self, changed: &HashSet<String>, mut found: HashMap<String, Listed>) {
        self.tables.retain(|table, _| !changed.contains(table));
        self.names.retain(|_, table| !changed.contains(table));

        self.unusable.retain(|table| !changed.contains(table));

        // only now: one may have the name another had
        for table in changed {
            if let Some(new) = found.remove(table) {
                self.names.insert(new.name.clone(), table.clone());
                self.tables.insert(table.clone(), new);
            }
        }
    }

    /// The comments of a table that lead to no table of the API. Without one
    /// that is missing, the table still works.
    fn lost_references(&self, table: &str) -> Vec<String> {
        let leads = self.tables.get(table).into_iter().flat_map(|listed| &listed.references);
        let is_lost = |lead: &&Lead| {
            lead.is_comment && self.target(lead).is_none() && !self.taken.has_table(&lead.schema, &lead.table)
        };
        let lost = leads.filter(is_lost).map(|Lead { schema, table: target, column, .. }| {
            format!("\"{table}\": column \"{column}\" references \"{schema}.{target}\", which the API does not have")
        });
        lost.collect()
    }

    fn target(&self, lead: &Lead) -> Option<(&String, &Listed)> {
        let is_usable = lead.schema == self.schema && !self.unusable.contains(&lead.table);
        is_usable.then(|| self.tables.get_key_value(&lead.table)).flatten()
    }

    /// What the field of this lead may be called.
    fn field_names(&self, lead: &Lead) -> Vec<String> {
        match self.target(lead) {
            Some((_, target)) => lead.names(&target.name),
            None => lead.names(&camel_case(&lead.table)),
        }
    }

    /// The tables that a request with these `names` may need: those it has, and
    /// those the fields it names lead to. May be more than it needs, never less.
    pub fn named(&self, names: &HashSet<String>) -> Named {
        let mut named = Named::default();
        let mut waiting: Vec<&String> = names.iter().flat_map(|name| self.by_field(name)).collect();
        while let Some(table) = waiting.pop() {
            let Some(listed) = self.tables.get(table).filter(|_| named.tables.insert(table.clone())) else { continue };
            for lead in &listed.references {
                let fields: Vec<_> = self.field_names(lead).into_iter().filter(|name| names.contains(name)).collect();
                if !fields.is_empty() {
                    waiting.extend(self.target(lead).map(|(table, _)| table));
                }

                named.fields.extend(fields);
            }
        }

        named
    }

    /// The tables a field or type with this name may be made of. There are several
    /// when one is called like the way back of another, and what the name means must
    /// not depend on which of them are loaded.
    fn by_field(&self, word: &str) -> Vec<&String> {
        // a type begins with a capital
        let word = lower_first(word);
        let suffixed = SUFFIXES.iter().filter_map(|suffix| word.strip_suffix(suffix));

        // the way back of one of several references: `salesByAuthor`
        let back = word.match_indices("By").map(|(at, _)| &word[..at]);
        suffixed.chain(back).chain([&*word]).filter_map(|name| self.names.get(name)).collect()
    }

    /// The tables that the conditions of these grants lead to.
    pub fn behind(&self, granted: &Granted) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        for (table, grants) in granted {
            let conditions = grants.iter().flat_map(|grant| &grant.conditions);
            conditions.for_each(|condition| self.follow(Some(table), condition.json(), &mut found));
        }

        found
    }

    /// Adds the tables that `conditions` on a table lead to, which name them as the
    /// database does; `None` is one of the app's own. What is wrong with them is left
    /// to who reads them.
    fn follow(&self, table: Option<&str>, conditions: &Json, found: &mut BTreeSet<String>) {
        let fields = match conditions {
            Json::Object(fields) => fields,
            Json::Array(all) => return all.iter().for_each(|one| self.follow(table, one, found)),
            _ => return,
        };

        for (name, there) in fields {
            if ["AND", "OR", "NOT"].contains(&&**name) {
                self.follow(table, there, found);
                continue;
            }

            if let Some((source, _)) =
                self.tables.get_key_value(name).filter(|(source, _)| self.leads_to(source, table))
            {
                found.insert(source.clone());
                self.follow(Some(source), there, found);
                continue;
            }

            let Some(table) = table else {
                // a relation between the app's own
                self.follow(None, there, found);
                continue;
            };

            let listed = self.tables.get(table).filter(|_| !compares(there));
            for lead in listed.into_iter().flat_map(|listed| &listed.references).filter(|lead| lead.column == *name) {
                let target = self.target(lead).map(|(table, _)| table);
                found.extend(target.cloned());
                self.follow(target.map(|table| &**table), there, found);
            }
        }
    }

    /// Whether `source` references `table`, or for `None` one of the app's own.
    fn leads_to(&self, source: &str, table: Option<&str>) -> bool {
        if self.unusable.contains(source) {
            return false;
        }

        let leads = self.tables.get(source).into_iter().flat_map(|listed| &listed.references);
        leads.into_iter().any(|lead| self.target(lead).map(|(table, _)| &**table) == table)
    }

    /// The tables made at runtime that a table references.
    pub fn targets(&self, table: &str) -> impl Iterator<Item = &String> {
        let leads = self.tables.get(table).into_iter().flat_map(|listed| &listed.references);
        leads.filter_map(|lead| Some(self.target(lead)?.0))
    }

    /// These tables and those they reference, so many `levels` away, the nearest first and
    /// not more than `most` of them. Not those that reference them: there may be thousands.
    pub fn with_targets(&self, tables: BTreeSet<String>, levels: usize, most: usize) -> BTreeSet<String> {
        let mut all = tables.clone();
        let mut last = tables;
        for _ in 0..levels {
            let next = last.iter().flat_map(|table| self.targets(table)).filter(|table| !all.contains(*table));
            last = next.cloned().collect();
            let room = most.saturating_sub(all.len());
            all.extend(last.iter().take(room).cloned());
        }

        all
    }

    /// The tables behind `after` whose name has `text` in it, by their names in
    /// the API, which come first.
    pub fn search(&self, text: &str, after: &str) -> Vec<(String, String)> {
        let text = text.to_lowercase();
        let has = |name: &str| name.to_lowercase().contains(&text);
        let found = self.names.iter().filter(|(name, table)| name.as_str() > after && (has(name) || has(table)));
        let mut found: Vec<(&String, &String)> = found.collect();
        found.sort_unstable();
        found.into_iter().map(|(name, table)| (name.clone(), table.clone())).collect()
    }
}

fn left_out(table: &str, problem: &str) -> String {
    format!("\"{table}\" is left out: {problem}")
}

fn taken_by(table: &str, name: &str, owner: &str) -> String {
    left_out(table, &format!("its name `{name}` in the API is taken by {owner}"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::api::TableGrant;
    use crate::api::runtime_schema::names::names_in;

    fn row(name: &str, references: &[(&str, &str)]) -> Row {
        let lead = |(column, table): &(&str, &str)| Lead {
            schema: "reports".into(),
            table: (*table).into(),
            column: (*column).into(),
            single: true,
            called: None,
            is_comment: false,
        };

        Row {
            name: name.into(),
            has_key: true,
            hash: String::new(),
            references: references.iter().map(lead).collect(),
            comment: None,
            columns: vec![],
        }
    }

    fn called(name: &str, comment: &str, columns: &[(&str, &str)]) -> Row {
        let commented =
            |(column, comment): &(&str, &str)| Commented { column: (*column).into(), comment: (*comment).into() };

        Row { comment: Some(comment.into()), columns: columns.iter().map(commented).collect(), ..row(name, &[]) }
    }

    fn directory(rows: Vec<Row>) -> Directory {
        let mut directory = Directory::new("reports", Taken::default());
        assert_eq!(directory.update(rows, None).skipped, Vec::<String>::new());
        directory
    }

    fn joined(tables: BTreeSet<String>) -> String {
        tables.into_iter().collect::<Vec<_>>().join(" ")
    }

    fn named(directory: &Directory, text: &str) -> String {
        joined(directory.named(&names_in(text, json!({})).all).tables)
    }

    fn sales() -> Directory {
        directory(vec![
            row("sales_q1", &[("region_id", "regions"), ("previous_id", "sales_q1")]),
            row("regions", &[("country_id", "countries")]),
            row("countries", &[]),
            row("stock", &[]),
        ])
    }

    #[test]
    fn finds_the_tables_of_a_request() {
        let named = |text: &str| named(&sales(), text);
        assert_eq!(named("{ users { name } }"), "");
        assert_eq!(named("{ salesQ1 { id } }"), "sales_q1");
        assert_eq!(named("{ salesQ1Count stockByKey(id: 1) { id } }"), "sales_q1 stock");
        assert_eq!(named("{ salesQ1 { region { country { id } } } }"), "countries regions sales_q1");
        // a field of this name on something else
        assert_eq!(named("{ users { region { id } } }"), "");
        assert_eq!(named("{ users { salesQ1ByPrevious { id } } }"), "sales_q1");
        // what a name means doesn't depend on which of the two is loaded
        let twins = directory(vec![row("sales", &[]), row("sales_by_region", &[])]);
        assert_eq!(super::tests::named(&twins, "{ regions { salesByRegion { id } } }"), "sales sales_by_region");
        assert_eq!(named("{ users { ... on SalesQ1 { id } } }"), "sales_q1");
    }

    #[test]
    fn comments_name_tables_and_leads() {
        let directory = directory(vec![
            called(
                "t2",
                "@name report",
                &[("f7", "@name attachment @references reports.t5"), ("f8", "@references t5")],
            ),
            called("t5", "@name file", &[]),
        ]);

        assert_eq!(named(&directory, "{ t2 { id } }"), "");
        assert_eq!(named(&directory, "{ report { id } }"), "t2");
        assert_eq!(named(&directory, "{ report { attachment { id } } }"), "t2 t5");
        assert_eq!(named(&directory, "{ report { file { id } } }"), "t2 t5");
        assert_eq!(named(&directory, "{ fileByKey(id: 1) { reportByAttachment { id } } }"), "t2 t5");
    }

    #[test]
    fn a_name_stays_with_who_has_it() {
        let mut directory = directory(vec![called("t2", "@name sales", &[])]);
        let rows = || vec![called("t1", "@name sales", &[]), called("t2", "@name sales", &[])];
        for names in [Some(["t1".to_owned()]), None] {
            let names = names.as_ref().map(|names| &names[..]);
            let read = rows().into_iter().filter(|row| names.is_none_or(|names| names.contains(&row.name)));
            let changes = directory.update(read.collect(), names);
            assert!(changes.tables.is_empty(), "{:?}", changes.tables);
            assert!(changes.skipped[0].contains("\"t1\"") && changes.skipped[0].contains("\"t2\""));
        }

        // both change at once: each has the name of the other now
        let mut directory = self::directory(vec![called("a", "@name x", &[]), called("b", "@name y", &[])]);
        let swapped = vec![called("a", "@name y", &[]), called("b", "@name x", &[])];
        let changes = directory.update(swapped, None);
        assert_eq!((changes.tables.len(), changes.skipped.len()), (2, 0), "{:?}", changes.skipped);
        assert_eq!((directory.table("x").unwrap().as_str(), directory.table("y").unwrap().as_str()), ("b", "a"));

        // `salesCount` is the count of `sales`
        let changes = directory.update(vec![row("sales", &[]), row("sales_count", &[])], None);
        assert_eq!(changes.skipped.len(), 1);
    }

    #[test]
    fn follows_the_conditions_of_rules() {
        let directory = sales();
        let behind = |table: &str, rows: Json| {
            joined(directory.behind(&Granted::from([(table.to_owned(), vec![TableGrant::read(table).when(rows)])])))
        };

        assert_eq!(behind("sales_q1", json!({ "stock": { "eq": 1 } })), "");
        assert_eq!(behind("sales_q1", json!({ "region_id": { "eq": 1 } })), "", "its own column is enough");
        assert_eq!(behind("sales_q1", json!({ "region_id": { "name": { "eq": "a" } } })), "regions");
        let deep = json!({ "OR": [{ "NOT": { "region_id": { "AND": [{ "country_id": { "name": "a" } }] } } }] });
        assert_eq!(behind("sales_q1", deep), "countries regions");
        assert_eq!(behind("countries", json!({ "regions": { "sales_q1": { "id": 1 } } })), "regions sales_q1");
        assert_eq!(behind("countries", json!({ "stock": { "id": 1 } })), "");
    }
}
