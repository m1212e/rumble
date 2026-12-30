//! Guarded writes that break a constraint of the database, like a second
//! account with one e-mail address. The caller hears what kind of mistake it
//! was, but none of Postgres' words, which hold values and the names of tables.

use serde_json::json;

use super::write::Allowed;
use crate::engine::pubsub::ChangeKind;
use crate::engine::session::Session;
use crate::engine::sql_bridge::{split_table_name, unescaped};
use crate::engine::{DatabaseError, Error, ErrorCode, text_rows};

/// The columns of the constraint `name` of `table`, or of its index of that
/// name: a unique index needs no constraint.
const COLUMNS: &str = "
    with broken as (select $1::jsonb ->> 'table' as of, $1::jsonb ->> 'name' as name),
    keys as (
        select conrelid as relid, conkey::int2[] as numbers
        from pg_constraint, broken where conname = name and conrelid <> 0
        union all
        select indrelid, indkey::int2[]
        from pg_index join pg_class index on index.oid = indexrelid, broken where relname = name)
    select coalesce(jsonb_agg(distinct attname), '[]')::text
    from keys
    join pg_class c on c.oid = relid
    join broken on relname = of
    join pg_attribute a on attrelid = relid and attnum = any(numbers)";

/// What a write did wrong.
#[derive(Clone, Copy)]
enum Broken {
    /// Another row has the same values.
    Taken,

    /// Rows that refer to this one keep it.
    Referred,

    /// The row refers to one that does not exist.
    Dangling,

    /// A column without a value needs one.
    Missing,

    /// A value the table doesn't allow.
    Refused,
}

impl Broken {
    /// By the SQLSTATE of a write of `kind` to `table`. `None` for what is no
    /// mistake of the caller, such as a trigger that fails on another table.
    fn of(error: &DatabaseError, kind: ChangeKind, table: &str) -> Option<Self> {
        let is_own = error.table.as_deref() == Some(table);
        match error.code.as_str() {
            "23503" if is_own && kind != ChangeKind::Delete => Some(Self::Dangling),
            // Postgres names the table whose rows refer to it
            "23503" | "23001" if kind != ChangeKind::Insert => Some(Self::Referred),
            "23505" | "23P01" if is_own => Some(Self::Taken),
            "23502" if is_own => Some(Self::Missing),
            "23514" if is_own => Some(Self::Refused),
            _ => None,
        }
    }

    fn error(self, model: &str) -> Error {
        let (code, message) = match self {
            Self::Taken => (ErrorCode::Conflict, format!("Another `{model}` has the same values.")),
            Self::Referred => (ErrorCode::Conflict, format!("Other rows still refer to this `{model}`.")),
            Self::Dangling => (ErrorCode::BadRequest, format!("This `{model}` refers to a row that does not exist.")),
            Self::Missing => (ErrorCode::BadRequest, format!("This `{model}` lacks a value it needs.")),
            Self::Refused => (ErrorCode::BadRequest, format!("This `{model}` has a value that is not allowed.")),
        };

        Error::new(message).with_code(code)
    }
}

impl Session {
    /// What a write gave, with an error the caller understands if it broke a
    /// constraint. Asks for the columns once the write was taken back, as
    /// Postgres answers nothing before.
    pub(super) async fn explained<T>(
        &self,
        written: Result<T, Error>,
        write: &Allowed,
        kind: ChangeKind,
    ) -> Result<T, Error> {
        let e = match written {
            Ok(written) => return Ok(written),
            Err(e) => e,
        };

        let model = &write.model;
        let table = self.shared.db.schema().table_for(model.id).name.clone();
        let table = unescaped(split_table_name(&table).1);
        let read = |database: &DatabaseError| Some((database.clone(), Broken::of(database, kind, &table)?));
        let Some((database, broken)) = e.database(self.shared.read_database_error).as_ref().and_then(read) else {
            return Err(e);
        };

        let columns = match broken {
            Broken::Referred => vec![],
            _ => self.columns_of(&database).await.unwrap_or_else(|error| {
                tracing::debug!(%error, "the columns of a constraint can't be read");
                vec![]
            }),
        };

        let mut names = Vec::new();
        for column in &model.columns {
            let name = self.shared.column_name(model.id, column.index);
            if name.is_some_and(|name| columns.contains(&name)) && self.may_know(write, column.index).await {
                names.push(column.name.clone());
            }
        }

        Err(broken.error(&model.name).with_columns(names).caused_by(e))
    }

    /// The columns, as the database names them, that a constraint is about.
    async fn columns_of(&self, error: &DatabaseError) -> Result<Vec<String>, Error> {
        if let Some(column) = &error.column {
            return Ok(vec![column.clone()]);
        }

        let Some(constraint) = &error.constraint else { return Ok(vec![]) };
        let broken = json!({ "table": error.table, "name": constraint }).to_string();
        let columns = text_rows::one_for(&mut *self.db().await?, COLUMNS, &broken).await?;
        serde_json::from_str(&columns).map_err(|e| Error::new(e.to_string()))
    }

    /// Whether the caller reads or writes the column on any row.
    async fn may_know(&self, write: &Allowed, column: usize) -> bool {
        let reads = self.ability(write.model.id, &self.shared.read_action).await;
        write.ability.shows(column) || reads.is_ok_and(|reads| reads.shows(column))
    }
}
