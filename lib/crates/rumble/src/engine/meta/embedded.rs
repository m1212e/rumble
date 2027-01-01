//! Embedded Toasty structs and enums (`#[derive(toasty::Embed)]`): fields of
//! a model that hold several values, kept in columns of the model's table.

use serde_json::{Map, Value as Json};
use toasty_core::schema::Name;
use toasty_core::schema::app::{EmbeddedEnum, EmbeddedStruct, Model};
use toasty_core::schema::db;

use std::collections::HashMap;

use toasty_core::schema::app::{Field, FieldId, FieldPrimitive, FieldTy, ModelId, Schema};
use toasty_core::stmt::{self, Type, Value};

use super::column::item_type;
use super::{ColumnMeta, EnumMeta, Junction, Meta, ModelHints, RelationMeta, ScalarKind};
use crate::engine::Error;
use crate::engine::graphql::camel_case;
use crate::engine::value::text::TextType;

/// An embedded type that is an object in the API. Two kinds are plain values
/// there instead: a newtype (`struct Email(String)`) is what it wraps, and an
/// enum without data is a GraphQL enum.
#[derive(Debug, Clone)]
pub struct EmbeddedMeta {
    /// The GraphQL type name.
    pub name: String,

    pub shape: EmbeddedShape,
}

#[derive(Debug, Clone)]
pub enum EmbeddedShape {
    /// The fields of a struct; their `index` is their place in the struct.
    Struct(Vec<ColumnMeta>),

    /// An enum whose variants carry data: the field `variant` names the one a
    /// row has, and an object per variant with fields holds its data.
    Enum { variant: ColumnMeta, variants: Vec<VariantMeta> },
}

/// A variant with fields.
#[derive(Debug, Clone)]
pub struct VariantMeta {
    /// The field of the enum's object that holds the data.
    pub name: String,

    /// The GraphQL type of that object.
    pub type_name: String,

    /// What the database holds for this variant.
    pub stored: Value,

    pub fields: Vec<ColumnMeta>,
}

impl Meta {
    /// The type of the enum with data that is at `steps` in a column, or part
    /// of the struct there.
    pub(crate) fn enum_with_data(&self, column: &ColumnMeta, steps: &[usize]) -> Option<&str> {
        let ScalarKind::Embedded(i) = column.kind else { return None };
        if column.list {
            return None;
        }

        let EmbeddedMeta { name, shape } = &self.embedded[i];
        match (shape, steps.get(column.wrapped..).unwrap_or_default()) {
            (EmbeddedShape::Enum { .. }, []) => Some(name),
            (EmbeddedShape::Struct(fields), []) => fields.iter().find_map(|f| self.enum_with_data(f, &[])),
            (EmbeddedShape::Struct(fields), [field, inside @ ..]) => {
                self.enum_with_data(fields.iter().find(|f| f.index == *field)?, inside)
            }
            (EmbeddedShape::Enum { variant, variants }, [index, field, inside @ ..]) => {
                let ScalarKind::Enum(e) = variant.kind else { return None };
                let stored = self.enums[e].stored.get(index.checked_sub(1)?)?;
                let fields = &variants.iter().find(|v| v.stored == *stored)?.fields;
                self.enum_with_data(fields.iter().find(|f| f.index == *field)?, inside)
            }
            _ => None,
        }
    }
}

/// The field that tells which variant a row has.
const VARIANT: &str = "variant";

impl EmbeddedMeta {
    /// The fields clients can filter by. Of an enum with data that is only
    /// the variant.
    pub(crate) fn filterable(&self) -> &[ColumnMeta] {
        match &self.shape {
            EmbeddedShape::Struct(fields) => fields,
            EmbeddedShape::Enum { variant, .. } => std::slice::from_ref(variant),
        }
    }

    /// Every column in it, those of all variants included.
    pub(crate) fn columns(&self) -> Vec<&ColumnMeta> {
        match &self.shape {
            EmbeddedShape::Struct(fields) => fields.iter().collect(),
            EmbeddedShape::Enum { variant, variants } => {
                std::iter::once(variant).chain(variants.iter().flat_map(|v| &v.fields)).collect()
            }
        }
    }

    /// The GraphQL names of its object type and those of its variants.
    pub(super) fn type_names(&self) -> Vec<&str> {
        let variants = match &self.shape {
            EmbeddedShape::Struct(_) => &[][..],
            EmbeddedShape::Enum { variants, .. } => variants,
        };

        std::iter::once(self.name.as_str()).chain(variants.iter().map(|v| v.type_name.as_str())).collect()
    }

    pub(super) fn to_json(&self, meta: &Meta, value: &Value) -> Result<Json, Error> {
        let object = match (&self.shape, value) {
            (EmbeddedShape::Struct(fields), Value::Record(record)) => object(meta, fields, &record.fields)?,
            (EmbeddedShape::Enum { variant, variants }, Value::Record(record)) => {
                let stored = &record.fields[0];
                let mut out = Map::from_iter([(VARIANT.to_owned(), variant.to_json(meta, stored)?)]);
                if let Some(v) = variants.iter().find(|v| v.stored == *stored) {
                    out.insert(v.name.clone(), Json::Object(object(meta, &v.fields, &record.fields[1..])?));
                }

                out
            }
            // a variant without fields
            (EmbeddedShape::Enum { variant, .. }, stored) => {
                Map::from_iter([(VARIANT.to_owned(), variant.to_json(meta, stored)?)])
            }
            (EmbeddedShape::Struct(_), _) => return Ok(Json::Null),
        };

        Ok(Json::Object(object))
    }

    /// The value from what the planner's SQL returns for it: an array of the
    /// fields, after the variant for an enum, or a variant without fields. From
    /// a JSON column it is an object.
    pub(super) fn read_planned(&self, meta: &Meta, json: Json) -> Result<Value, Error> {
        let mut parts = match (json, &self.shape) {
            (Json::Array(parts), _) => parts.into_iter(),
            (Json::Object(mut document), EmbeddedShape::Struct(fields)) => {
                let parts = fields.iter().map(|f| document.remove(&f.document_key).unwrap_or_default());
                parts.collect::<Vec<_>>().into_iter()
            }
            (stored, EmbeddedShape::Enum { variant, .. }) => return variant.read_planned(meta, stored),
            (other, EmbeddedShape::Struct(_)) => {
                return Err(Error::new(format!("expected the fields of `{}`, got {other}", self.name)));
            }
        };

        let mut values = Vec::with_capacity(parts.len());
        let fields = match &self.shape {
            EmbeddedShape::Struct(fields) => fields,
            EmbeddedShape::Enum { variant, variants } => {
                let stored = variant.read_planned(meta, parts.next().unwrap_or_default())?;
                let variant = variants.iter().find(|v| v.stored == stored);
                values.push(stored);
                &variant.ok_or_else(|| Error::new(format!("`{}` has no such variant", self.name)))?.fields
            }
        };

        // relations are no columns, but have their place in the record
        let first = values.len();
        values.resize(first + fields.last().map_or(0, |f| f.index + 1), Value::Null);
        for (field, part) in fields.iter().zip(parts) {
            values[first + field.index] = field.read_planned(meta, part)?;
        }

        Ok(Value::Record(stmt::ValueRecord::from_vec(values)))
    }
}

fn object(meta: &Meta, fields: &[ColumnMeta], values: &[Value]) -> Result<Map<String, Json>, Error> {
    fields.iter().map(|f| Ok((f.name.clone(), f.to_json(meta, &values[f.index])?))).collect()
}

/// Whether a column holds single times with microseconds, in a type of Postgres
/// that compares them as such.
fn holds_microseconds(column: &FieldPrimitive) -> bool {
    match (&column.ty, &column.storage_ty) {
        (Type::List(_), _) => false,
        (_, Some(db::Type::Timestamp(digits) | db::Type::DateTime(digits))) => *digits > 3,
        (ty, Some(db::Type::Custom(_))) => *ty == Type::String,
        (ty, None) => matches!(TextType::of(ty), Some(TextType::Timestamp | TextType::DateTime)),
        _ => false,
    }
}

/// Reads the columns of the models, and the embedded types they use.
pub(super) struct Reader<'a> {
    schema: &'a Schema,
    hints: &'a ModelHints,
    pub enums: Vec<EnumMeta>,
    pub embedded: Vec<EmbeddedMeta>,

    /// The embedded types read so far.
    kinds: HashMap<ModelId, ScalarKind>,
}

impl<'a> Reader<'a> {
    pub fn new(schema: &'a Schema, hints: &'a ModelHints) -> Self {
        Self { schema, hints, enums: hints.enums.clone(), embedded: vec![], kinds: HashMap::new() }
    }

    /// The columns that lead to other tables. They don't depend on which tables made
    /// at runtime there are, as the type of a column would change with them.
    pub fn leading(&self, model: ModelId, relations: &[RelationMeta]) -> Vec<usize> {
        self.hints.leading.get(&model).cloned().unwrap_or_else(|| {
            let own = relations.iter().filter(|r| !self.hints.kept_names.contains(&model.field(r.index)));
            own.flat_map(|r| r.source_fields.iter().copied()).collect()
        })
    }

    fn keeps_name(&self, field: &Field) -> bool {
        self.hints.host_named.contains(&field.id.model) || self.hints.kept_names.contains(&field.id)
    }

    /// The name of a field in the API.
    pub fn name(&self, field: &Field) -> String {
        match &field.name.app {
            Some(name) if self.keeps_name(field) => name.clone(),
            Some(name) => camel_case(name),
            None => format!("field{}", field.id.index),
        }
    }

    /// Whether the host says the one row of a relation is always there.
    pub fn is_required(&self, field: &Field) -> bool {
        self.hints.required.contains(&field.id)
    }

    /// The table a relation leads through.
    pub fn junction(&self, relation: FieldId) -> Option<Junction> {
        self.hints.junctions.get(&relation).cloned()
    }

    /// A field that holds values; `None` for a relation.
    pub fn column(&mut self, field: &Field) -> Result<Option<ColumnMeta>, Error> {
        match &field.ty {
            FieldTy::Primitive(column) => self.primitive(field, column).map(Some),
            FieldTy::Embedded(embedded) => self.embedded_column(field, embedded.target),
            _ => Ok(None),
        }
    }

    fn primitive(&mut self, field: &Field, column: &FieldPrimitive) -> Result<ColumnMeta, Error> {
        let kind = match (item_type(&column.ty), self.hints.kinds.get(&field.id)) {
            // a struct, or a list of them, in a JSON column
            (Type::Model(target), _) => self.kind(self.schema.model(*target))?,
            (_, Some(kind)) => *kind,
            (_, None) => ScalarKind::from_type(&column.ty),
        };

        Ok(ColumnMeta {
            scalar: self.hints.scalars.get(&field.id).cloned(),
            list: matches!(column.ty, Type::List(_)),
            text: column.ty == Type::String && kind == ScalarKind::String && column.storage_ty.is_none(),
            uuid: matches!(&column.storage_ty, Some(db::Type::Custom(name)) if name == "uuid"),
            finer_than_clients_see: kind == ScalarKind::DateTime
                && holds_microseconds(column)
                && !self.hints.milliseconds.contains(&field.id)
                && !self.hints.scalars.contains_key(&field.id),
            ..ColumnMeta::new(field, self.name(field), column.ty.clone(), kind)
        })
    }

    fn embedded_column(&mut self, field: &Field, target: ModelId) -> Result<Option<ColumnMeta>, Error> {
        let schema = self.schema;
        let model = schema.model(target);
        if let Model::EmbeddedStruct(EmbeddedStruct { fields, .. }) = model
            && let [inner] = &fields[..]
            && inner.name.app.is_none()
        {
            let Some(inner) = self.column(inner)? else { return Ok(None) };

            return Ok(Some(ColumnMeta {
                index: field.id.index,
                name: self.name(field),
                wrapped: inner.wrapped + 1,
                nullable: field.nullable || inner.nullable,
                primary_key: field.primary_key,
                ..inner
            }));
        }

        let kind = self.kind(model)?;
        let ty = match model {
            Model::EmbeddedEnum(e) if !e.has_data_variants() => e.discriminant.ty.clone(),
            _ => Type::Model(target),
        };

        Ok(Some(ColumnMeta::new(field, self.name(field), ty, kind)))
    }

    /// The kind of an embedded type, reading it when it is a new one.
    fn kind(&mut self, model: &Model) -> Result<ScalarKind, Error> {
        if let Some(kind) = self.kinds.get(&model.id()) {
            return Ok(*kind);
        }

        let name = model.name().upper_camel_case();
        match model {
            Model::Root(_) => Err(Error::new(format!("the model `{name}` can't be embedded"))),
            Model::EmbeddedEnum(e) if !e.has_data_variants() => {
                let kind = self.variants(name, e);
                self.kinds.insert(e.id, kind);
                Ok(kind)
            }
            _ => {
                // known before its fields are read: they may hold it again
                let index = self.embedded.len();
                let shape = EmbeddedShape::Struct(vec![]);
                self.embedded.push(EmbeddedMeta { name: name.clone(), shape });
                self.kinds.insert(model.id(), ScalarKind::Embedded(index));

                self.embedded[index].shape = match model {
                    Model::EmbeddedEnum(e) => self.enum_with_data(&name, e)?,
                    _ => EmbeddedShape::Struct(self.columns(model.fields())?),
                };

                Ok(ScalarKind::Embedded(index))
            }
        }
    }

    /// The variants of an enum as a GraphQL enum called `name`.
    fn variants(&mut self, name: String, e: &EmbeddedEnum) -> ScalarKind {
        let value = |variant: &Name| variant.snake_case().to_uppercase();

        self.enums.push(EnumMeta {
            name,
            values: e.variants.iter().map(|v| value(&v.name)).collect(),
            stored: e.variants.iter().map(|v| v.discriminant.clone()).collect(),
        });

        ScalarKind::Enum(self.enums.len() - 1)
    }

    fn enum_with_data(&mut self, name: &str, e: &EmbeddedEnum) -> Result<EmbeddedShape, Error> {
        let variant = ColumnMeta {
            index: 0,
            name: VARIANT.into(),
            document_key: String::new(),
            kind: self.variants(format!("{name}Variant"), e),
            scalar: None,
            list: false,
            text: false,
            uuid: false,
            finer_than_clients_see: false,
            ty: e.discriminant.ty.clone(),
            wrapped: 0,
            nullable: false,
            primary_key: false,
        };

        let mut variants = Vec::new();
        for (index, v) in e.variants.iter().enumerate() {
            let fields = e.variant_fields(index);
            if fields.is_empty() {
                continue;
            }

            let field_name = camel_case(&v.name.snake_case());
            if field_name == VARIANT {
                return Err(Error::new(format!("a variant of `{name}` can't be called `Variant`")));
            }

            variants.push(VariantMeta {
                name: field_name,
                type_name: format!("{name}{}", v.name.upper_camel_case()),
                stored: v.discriminant.clone(),
                fields: self.columns(fields)?,
            });
        }

        Ok(EmbeddedShape::Enum { variant, variants })
    }

    /// The columns among `fields`, by their place there.
    fn columns(&mut self, fields: &[Field]) -> Result<Vec<ColumnMeta>, Error> {
        let mut columns = Vec::new();
        for (index, field) in fields.iter().enumerate() {
            let Some(mut column) = self.column(field)? else { continue };
            column.index = index;

            if fields.len() == 1 && is_unnamed(field) {
                column.name = "value".into();
            }

            columns.push(column);
        }

        Ok(columns)
    }
}

/// The field of `Email(String)`, which Toasty calls `inner` in a variant.
fn is_unnamed(field: &Field) -> bool {
    field.name.app.as_deref().is_none_or(|name| name == "inner")
}
