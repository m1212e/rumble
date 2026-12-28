//! What rumble needs to know about each model, read once from the Toasty
//! app schema. Works the same for `#[derive(Model)]` structs and for models
//! a host makes at runtime (see [`ModelHints`]).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use toasty_core::schema::app::{BelongsTo, Field, FieldId, FieldPrimitive, FieldTy, Has, ModelId, ModelRoot, Schema};
use toasty_core::stmt::{self, Expr, Path, Type, Value};

mod embedded;

pub use embedded::{EmbeddedMeta, EmbeddedShape, VariantMeta};

use crate::graphql::camel_case;
use crate::types::{Codec, ScalarType};
use crate::{Error, ErrorCode, time_text};
use embedded::Reader;

/// The scalar kinds rumble maps to GraphQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScalarKind {
    String,
    Int,

    /// Integers beyond 32 bits, the `BigInt` scalar.
    BigInt,

    Float,
    Boolean,
    Json,

    /// A point in time, ISO 8601 text.
    DateTime,

    /// A calendar date, `YYYY-MM-DD`.
    Date,

    /// One of [`Meta::enums`], by index.
    Enum(usize),

    /// One of [`Meta::embedded`], by index.
    Embedded(usize),

    /// A primary or foreign key: `ID`, sent as a string whatever the
    /// column's type.
    Id,
}

impl ScalarKind {
    pub(crate) fn from_type(ty: &Type) -> Self {
        match ty {
            Type::List(inner) => Self::from_type(inner),
            Type::String | Type::Uuid => ScalarKind::String,
            Type::I8 | Type::I16 | Type::I32 | Type::U8 | Type::U16 => ScalarKind::Int,
            // an `Int` has 32 bits with a sign, which is too few for a `u32`
            Type::U32 | Type::I64 | Type::U64 => ScalarKind::BigInt,
            Type::F32 | Type::F64 => ScalarKind::Float,
            Type::Bool => ScalarKind::Boolean,
            // most are behind Toasty features (jiff, rust_decimal, bigdecimal, net)
            other => match format!("{other:?}").as_str() {
                "Timestamp" | "Zoned" | "DateTime" => ScalarKind::DateTime,
                "Date" => ScalarKind::Date,
                // bytes as base64
                "Bytes" | "Time" | "Cidr" | "Inet" | "MacAddr" | "MacAddr8" => ScalarKind::String,
                "Decimal" | "BigDecimal" => ScalarKind::Float,
                _ => ScalarKind::Json,
            },
        }
    }

    /// Kinds with a fixed GraphQL scalar, in registration order.
    pub(crate) const BUILT_IN: [ScalarKind; 8] = [
        ScalarKind::String,
        ScalarKind::Int,
        ScalarKind::BigInt,
        ScalarKind::Float,
        ScalarKind::Boolean,
        ScalarKind::Json,
        ScalarKind::DateTime,
        ScalarKind::Date,
    ];

    /// Supports `gt`, `lt` and friends.
    pub(crate) fn ordered(self) -> bool {
        !matches!(
            self,
            ScalarKind::Boolean | ScalarKind::Json | ScalarKind::Enum(_) | ScalarKind::Embedded(_) | ScalarKind::Id
        )
    }
}

/// A database enum, exposed as a GraphQL enum.
#[derive(Debug, Clone, PartialEq)]
pub struct EnumMeta {
    /// The GraphQL type name, e.g. `MoodEnum`.
    pub name: String,

    pub values: Vec<String>,

    /// What the database holds for each of `values`; empty when that is the
    /// value itself.
    pub stored: Vec<Value>,
}

impl EnumMeta {
    /// Refuses JSON that is none of the values, nor a list of them.
    pub(crate) fn check(&self, json: &serde_json::Value) -> Result<(), Error> {
        match json {
            serde_json::Value::Null => Ok(()),
            serde_json::Value::Array(items) => items.iter().try_for_each(|item| self.check(item)),
            json if self.values.iter().any(|value| json == value) => Ok(()),
            json => Err(self.unknown(json)),
        }
    }

    fn unknown(&self, json: &serde_json::Value) -> Error {
        Error::new(format!("{json} is not a value of `{}`", self.name))
    }

    fn to_json(&self, stored: &Value) -> serde_json::Value {
        match self.stored.iter().position(|s| s == stored) {
            Some(i) => self.values[i].clone().into(),
            None => crate::value::to_json(stored),
        }
    }

    /// What the database holds for `json`: a value by its name, or as it is
    /// stored, which is how keys name it.
    fn parse(&self, json: &serde_json::Value) -> Result<Value, Error> {
        let is_stored = |s: &Value| crate::value::to_json(s) == *json;
        let index = self.values.iter().position(|v| json == v).or_else(|| self.stored.iter().position(is_stored));

        match index {
            Some(i) => Ok(self.stored[i].clone()),
            None => Err(self.unknown(json)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ColumnMeta {
    /// Index of the field in the Toasty model.
    pub index: usize,

    pub name: String,
    pub ty: Type,
    pub kind: ScalarKind,

    /// The host's scalar the API shows instead of `kind`, for every item of a
    /// list. `parse` makes what the database holds of a client's value, and
    /// `serialize` what clients get of that.
    pub scalar: Option<Arc<ScalarType>>,

    /// How many newtypes (`struct Email(String)`) are around the value. `ty`
    /// and `kind` are those of the value inside; Toasty has a record of one
    /// field per newtype around it.
    pub wrapped: usize,

    /// Holds an array of `kind`.
    pub list: bool,

    /// Plain text that fuzzy search can look at.
    pub text: bool,

    /// A `uuid` in the database, whose values are text here.
    pub uuid: bool,

    pub nullable: bool,
    pub primary_key: bool,
}

impl ColumnMeta {
    /// The type of the column, or of its items when it holds a list.
    pub fn item_type(&self) -> &Type {
        match &self.ty {
            Type::List(item) => item,
            ty => ty,
        }
    }

    /// Whether Toasty has a record for the value: a newtype, or an embedded
    /// type of several values.
    pub(crate) fn is_embedded(&self) -> bool {
        self.wrapped > 0 || (matches!(self.kind, ScalarKind::Embedded(_)) && !self.list)
    }

    /// The path to the value from the `model` that has the column.
    pub fn path(&self, model: ModelId) -> Path {
        self.path_from(Path::model(model))
    }

    /// The path to the value from the path to what has the column.
    pub(crate) fn path_from(&self, mut parent: Path) -> Path {
        parent.projection.push(self.index);
        (0..self.wrapped).for_each(|_| parent.projection.push(0));
        parent
    }

    /// The value inside of its newtypes.
    pub(crate) fn unwrap<'v>(&self, value: &'v Value) -> &'v Value {
        (0..self.wrapped).fold(value, |value, _| match value {
            Value::Record(record) => &record.fields[0],
            other => other,
        })
    }

    fn wrap(&self, value: Value) -> Value {
        if value.is_null() {
            return value;
        }

        (0..self.wrapped).fold(value, |value, _| Value::Record(stmt::ValueRecord::from_vec(vec![value])))
    }

    /// The name of its GraphQL type, or that of its items.
    pub(crate) fn type_name<'a>(&'a self, meta: &'a Meta) -> &'a str {
        match &self.scalar {
            Some(scalar) => &scalar.name,
            None => meta.type_name(self.kind),
        }
    }

    /// The value as JSON, the way the API shows it: JSON documents parsed,
    /// embedded structs as objects, the host's scalars serialized, everything
    /// else as is.
    pub fn to_json(&self, meta: &Meta, value: &Value) -> Result<serde_json::Value, Error> {
        let value = self.unwrap(value);
        let one = |value: &Value| match self.kind {
            _ if value.is_null() => Ok(serde_json::Value::Null),
            ScalarKind::Embedded(i) => meta.embedded[i].to_json(meta, value),
            ScalarKind::Enum(i) => Ok(meta.enums[i].to_json(value)),
            kind => {
                convert(self.scalar.as_ref().and_then(|s| s.serialize.as_ref()), crate::value::to_json_as(value, kind))
            }
        };

        match value {
            Value::List(items) => items.iter().map(one).collect(),
            value => one(value),
        }
    }

    /// A client's value as one of this column.
    pub(crate) fn client_value(&self, meta: &Meta, json: serde_json::Value) -> Result<Value, Error> {
        Ok(self.wrap(self.client_operand(meta, json)?))
    }

    /// A client's value to compare what is at [`path`](Self::path) with.
    pub(crate) fn client_operand(&self, meta: &Meta, json: serde_json::Value) -> Result<Value, Error> {
        let parse = self.scalar.as_ref().and_then(|s| s.parse.as_ref());
        let one = |json| match (self.kind, json) {
            (ScalarKind::DateTime, serde_json::Value::String(text)) => {
                let text = time_text::in_utc(&text).unwrap_or(text);
                Ok(serde_json::Value::String(time_text::for_postgres(text)))
            }
            (ScalarKind::Date, serde_json::Value::String(text)) => {
                Ok(serde_json::Value::String(time_text::for_postgres(text)))
            }
            (_, serde_json::Value::String(text)) if self.uuid && parse.is_none() && !is_uuid(&text) => {
                Err(Error::bad_request(format!("\"{text}\" is not a uuid")))
            }
            (_, json) => convert(parse, json),
        };

        let stored = match json {
            serde_json::Value::Array(items) if self.list => items.into_iter().map(one).collect::<Result<_, _>>()?,
            // GraphQL reads a single value as a list of one
            json if self.list && !json.is_null() => serde_json::Value::Array(vec![one(json)?]),
            json => one(json)?,
        };

        let value = self.operand(meta, &stored).map_err(|e| match e.code() {
            None if !e.is_internal() => e.with_code(ErrorCode::BadRequest),
            _ => e,
        })?;

        if fits_postgres(&value) { Ok(value) } else { Err(Error::bad_request(format!("{stored} is too large"))) }
    }

    /// A JSON value as a value of this column.
    pub fn from_json(&self, meta: &Meta, json: &serde_json::Value) -> Result<Value, Error> {
        Ok(self.wrap(self.operand(meta, json)?))
    }

    /// A JSON value to compare what is at [`path`](Self::path) with.
    pub(crate) fn operand(&self, meta: &Meta, json: &serde_json::Value) -> Result<Value, Error> {
        match self.kind {
            _ if json.is_null() => Ok(Value::Null),
            ScalarKind::Embedded(_) => {
                Err(Error::new(format!("`{}` holds several values: it can't be set or compared as one", self.name)))
            }
            ScalarKind::Enum(i) if !meta.enums[i].stored.is_empty() => meta.enums[i].parse(json),
            kind => {
                if let ScalarKind::Enum(i) = kind {
                    meta.enums[i].check(json)?;
                }

                crate::value::from_json_as(&self.ty, kind, json)
            }
        }
    }

    /// The value from what the planner's SQL returns for it.
    pub(crate) fn read_planned(&self, meta: &Meta, json: serde_json::Value) -> Result<Value, Error> {
        let value = match self.kind {
            _ if json.is_null() => Value::Null,
            ScalarKind::Embedded(i) => meta.embedded[i].read_planned(meta, json)?,
            _ => crate::value::from_json_owned(&self.ty, json)?,
        };

        Ok(self.wrap(value))
    }
}

/// `json` through the codec of a scalar, if it has one. No codec sees nulls.
fn convert(codec: Option<&Codec>, json: serde_json::Value) -> Result<serde_json::Value, Error> {
    match codec {
        Some(codec) if !json.is_null() => codec(json),
        _ => Ok(json),
    }
}

#[derive(Debug, Clone)]
pub struct RelationMeta {
    pub index: usize,
    pub name: String,
    pub target: ModelId,
    pub many: bool,
    pub nullable: bool,

    /// Fields on this model whose values identify the related rows.
    pub source_fields: Vec<usize>,

    /// The matching fields on the target model.
    pub target_fields: Vec<usize>,

    /// Which of those rows count as related, e.g. only published posts.
    pub filter: Option<Expr>,
}

impl RelationMeta {
    /// A relation whose keys are on `model`.
    fn belongs_to(model: &ModelRoot, field: &Field, relation: &BelongsTo, name: String) -> Self {
        let keys = &relation.foreign_key.fields;

        Self {
            index: field.id.index,
            name,
            target: relation.target,
            many: false,
            nullable: field.nullable || keys.iter().any(|key| model.fields[key.source.index].nullable),
            source_fields: keys.iter().map(|key| key.source.index).collect(),
            target_fields: keys.iter().map(|key| key.target.index).collect(),
            filter: None,
        }
    }

    /// A relation whose keys are those of the belongs-to on the other side.
    fn has(schema: &Schema, field: &Field, relation: &Has, reader: &Reader<'_>) -> Result<Self, Error> {
        let name = reader.name(field);
        let pair = &schema.model(relation.target).fields()[relation.pair_id.index];
        let FieldTy::BelongsTo(pair) = &pair.ty else {
            return Err(Error::new(format!("the pair of `{name}` is not a belongs-to relation")));
        };

        let keys = &pair.foreign_key.fields;

        Ok(Self {
            index: field.id.index,
            name,
            target: relation.target,
            many: relation.is_many(),
            nullable: !relation.is_many() && !reader.is_required(field),
            source_fields: keys.iter().map(|key| key.target.index).collect(),
            target_fields: keys.iter().map(|key| key.source.index).collect(),
            filter: None,
        })
    }

    /// [`RelationMeta::filter`], matching every row without one.
    pub fn rows(&self) -> Expr {
        self.filter.clone().unwrap_or_else(crate::filter::always)
    }
}

#[derive(Debug, Clone)]
pub struct ModelMeta {
    pub id: ModelId,

    /// The name the host addresses the model by, e.g. `users`.
    pub name: String,

    pub columns: Vec<ColumnMeta>,
    pub relations: Vec<RelationMeta>,

    /// Field indices of the primary key.
    pub primary_key: Vec<usize>,

    /// Number of Toasty fields, relations included.
    pub field_count: usize,
}

impl ModelMeta {
    pub fn column(&self, name: &str) -> Option<&ColumnMeta> {
        self.columns.iter().find(|c| c.name == name)
    }

    pub fn column_by_index(&self, index: usize) -> Option<&ColumnMeta> {
        self.columns.iter().find(|c| c.index == index)
    }

    /// [`column_by_index`](Self::column_by_index), an error for a relation.
    pub(crate) fn column_at(&self, index: usize) -> Result<&ColumnMeta, Error> {
        self.column_by_index(index)
            .ok_or_else(|| Error::new(format!("field {index} of `{}` is not a column", self.name)))
    }

    pub fn relation(&self, name: &str) -> Option<&RelationMeta> {
        self.relations.iter().find(|r| r.name == name)
    }

    pub(crate) fn relation_by_index(&self, index: usize) -> Option<&RelationMeta> {
        self.relations.iter().find(|r| r.index == index)
    }
}

/// All models, addressable by name and id.
#[derive(Debug, Clone, Default)]
pub struct Meta {
    models: Vec<ModelMeta>,

    /// Where each model is in `models`: embedded types have ids, too.
    positions: HashMap<ModelId, usize>,

    by_name: HashMap<String, ModelId>,
    pub enums: Vec<EnumMeta>,
    pub embedded: Vec<EmbeddedMeta>,
}

/// What the Toasty schema does not say about the models.
#[derive(Debug, Clone, Default)]
pub struct ModelHints {
    /// The name each model is addressed by, e.g. `blogPosts`; the model's name
    /// in camel case without.
    pub names: HashMap<ModelId, String>,

    /// Kind per (model, field index), when it differs from the Toasty type.
    pub kinds: HashMap<(ModelId, usize), ScalarKind>,

    /// The host's scalar per (model, field index), see [`ColumnMeta::scalar`].
    /// The model is also a newtype, whose scalar all its columns have.
    pub scalars: HashMap<(ModelId, usize), Arc<ScalarType>>,

    /// Relations of one row that the host says is always there.
    pub required: HashSet<FieldId>,

    /// Whether fields keep their names, as the host chose them. Otherwise
    /// they are names of Rust fields, and become camel case.
    pub host_names: bool,

    pub enums: Vec<EnumMeta>,
}

impl ModelMeta {
    fn read(schema: &Schema, root: &ModelRoot, name: String, reader: &mut Reader<'_>) -> Result<Self, Error> {
        let mut columns = Vec::new();
        let mut relations = Vec::new();
        for field in &root.fields {
            match &field.ty {
                FieldTy::BelongsTo(relation) => {
                    relations.push(RelationMeta::belongs_to(root, field, relation, reader.name(field)));
                }
                FieldTy::Has(relation) => {
                    relations.push(RelationMeta::has(schema, field, relation, reader)?);
                }
                _ => columns.extend(reader.column(field)?),
            }
        }

        mark_keys(&mut columns, &relations);

        Ok(Self {
            id: root.id,
            name,
            columns,
            relations,
            primary_key: root.primary_key_fields().map(|f| f.id.index).collect(),
            field_count: root.fields.len(),
        })
    }
}

impl Meta {
    /// Reads the models of `schema`.
    pub fn from_schema(schema: &Schema, hints: &ModelHints) -> Result<Self, Error> {
        let mut reader = Reader::new(schema, hints);
        let mut models = Vec::new();
        for root in schema.models().filter_map(|model| model.as_root()) {
            let name = hints.names.get(&root.id).cloned().unwrap_or_else(|| camel_case(&root.name.snake_case()));
            models.push(ModelMeta::read(schema, root, name, &mut reader)?);
        }

        models.sort_by_key(|m| m.id.0);

        let positions = models.iter().enumerate().map(|(i, m)| (m.id, i)).collect();
        let by_name = models.iter().map(|m| (m.name.clone(), m.id)).collect();
        let Reader { enums, embedded, .. } = reader;
        Ok(Self { models, positions, by_name, enums, embedded })
    }

    /// The GraphQL type name of a scalar kind.
    pub fn type_name(&self, kind: ScalarKind) -> &str {
        match kind {
            ScalarKind::String => "String",
            ScalarKind::Int => "Int",
            ScalarKind::BigInt => "BigInt",
            ScalarKind::Float => "Float",
            ScalarKind::Boolean => "Boolean",
            ScalarKind::Json => "JSON",
            ScalarKind::DateTime => "DateTime",
            ScalarKind::Date => "Date",
            ScalarKind::Enum(i) => &self.enums[i].name,
            ScalarKind::Embedded(i) => &self.embedded[i].name,
            ScalarKind::Id => "ID",
        }
    }

    pub fn model(&self, id: ModelId) -> &ModelMeta {
        &self.models[self.positions[&id]]
    }

    pub fn by_name(&self, name: &str) -> Result<&ModelMeta, Error> {
        self.by_name.get(name).map(|id| self.model(*id)).ok_or_else(|| Error::new(format!("unknown model `{name}`")))
    }

    /// Limits a relation to the related rows `filter` matches.
    pub(crate) fn filter_relation(&mut self, model: ModelId, name: &str, filter: Expr) -> Result<(), Error> {
        let m = &mut self.models[self.positions[&model]];
        let relation = m
            .relations
            .iter_mut()
            .find(|r| r.name == name)
            .ok_or_else(|| Error::new(format!("unknown relation `{name}` on `{}`", m.name)))?;

        // the row a key points at may not match
        relation.nullable = !relation.many;
        relation.filter = Some(filter);
        Ok(())
    }

    pub fn models(&self) -> impl Iterator<Item = &ModelMeta> {
        self.models.iter()
    }

    /// The GraphQL names of the embedded types.
    pub(crate) fn embedded_names(&self) -> impl Iterator<Item = &str> {
        let objects = self.embedded.iter().flat_map(|e| e.type_names());
        let enums = self.enums.iter().filter(|e| !e.stored.is_empty()).map(|e| e.name.as_str());
        objects.chain(enums)
    }

    /// Splits the fields a path leads through from `model` on: the relations
    /// it follows, and the column after them with its way into that column.
    pub(crate) fn split_path<'s>(&self, model: ModelId, steps: &'s [usize]) -> (Vec<&RelationMeta>, &'s [usize]) {
        let mut model = model;
        let mut relations = Vec::new();
        for step in steps {
            let Some(relation) = self.model(model).relation_by_index(*step) else { break };
            model = relation.target;
            relations.push(relation);
        }

        let column = &steps[relations.len()..];
        (relations, column)
    }
}

/// The kinds a key shows as `ID`.
const KEYS: [ScalarKind; 4] = [ScalarKind::String, ScalarKind::Int, ScalarKind::BigInt, ScalarKind::Float];

/// Primary and foreign keys of plain string or number type become `ID`,
/// whatever scalar they have.
fn mark_keys(columns: &mut [ColumnMeta], relations: &[RelationMeta]) {
    let foreign: Vec<usize> = relations.iter().flat_map(|r| r.source_fields.iter().copied()).collect();
    for c in columns {
        let key = c.primary_key || foreign.contains(&c.index);
        if key && !c.list && KEYS.contains(&c.kind) {
            c.kind = ScalarKind::Id;
            c.scalar = None;
        }
    }
}
/// Whether the largest integer type of Postgres holds `value`.
fn fits_postgres(value: &Value) -> bool {
    match value {
        Value::U64(n) => i64::try_from(*n).is_ok(),
        Value::List(items) => items.iter().all(fits_postgres),
        _ => true,
    }
}

/// Whether Postgres reads `text` as a uuid: 32 digits, in braces or not, with
/// hyphens after any four of them.
fn is_uuid(text: &str) -> bool {
    let inside = text.strip_prefix('{').and_then(|text| text.strip_suffix('}')).unwrap_or(text);
    let mut digits = 0;
    let mut after_hyphen = true;
    for c in inside.chars() {
        match c {
            '-' if digits % 4 == 0 && !after_hyphen => after_hyphen = true,
            c if c.is_ascii_hexdigit() => {
                digits += 1;
                after_hyphen = false;
            }
            _ => return false,
        }
    }

    digits == 32 && !after_hyphen
}
