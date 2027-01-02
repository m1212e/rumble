//! GraphQL types described as values instead of Rust types, for an app that learns
//! only at its start what they look like.

use crate::api::Rumble;
use crate::engine::types::{EnumType, InputType, ObjectType, Types};

impl Rumble {
    /// Adds an object type that no Rust type stands for, for example one an admin
    /// has described. Fields name it in [`returns`](crate::FieldBuilder::returns),
    /// other described types in their fields.
    ///
    /// ```ignore
    /// r.object_type(ObjectType {
    ///     name: "Flight".into(),
    ///     description: None,
    ///     fields: vec![TypedName::new("number", "String!"), TypedName::new("aircraft", "Aircraft")],
    /// });
    ///
    /// r.query_field("flights").returns("[Flight!]!").resolve(|r: Resolve<Me>| async move {
    ///     let with_aircraft = r.selection.has("aircraft");
    ///     Ok(Raw(load_flights(with_aircraft).await?))
    /// });
    /// ```
    ///
    /// This is for some types, not for thousands: all of them are built at the start,
    /// every caller sees their names, and with a [runtime schema](crate::RuntimeSchema)
    /// each small engine has a copy. For many, describe them when a request names them, see
    /// [`RuntimeSchema::entities`](crate::RuntimeSchema::entities).
    ///
    /// Panics if there is a type of this name.
    pub fn object_type(&self, ty: ObjectType) {
        self.describe("object_type()", &ty.name.clone(), |types| types.objects.insert(ty.name.clone(), ty));
    }

    /// Adds an input type, as [`object_type`](Self::object_type) does. Arguments
    /// name it in [`arg`](crate::FieldBuilder::arg).
    pub fn input_type(&self, ty: InputType) {
        self.describe("input_type()", &ty.name.clone(), |types| types.inputs.insert(ty.name.clone(), ty));
    }

    /// Adds an enum, as [`object_type`](Self::object_type) does. Resolvers get and
    /// return its values as strings.
    pub fn enum_type(&self, ty: EnumType) {
        self.describe("enum_type()", &ty.name.clone(), |types| types.enums.insert(ty.name.clone(), ty));
    }

    fn describe<T>(&self, what: &str, name: &str, add: impl FnOnce(&mut Types) -> Option<T>) {
        let is_new = self.configure(what, |b| {
            let is_new = !b.schema.types.has(name);
            if is_new {
                add(&mut b.schema.types);
            }

            is_new
        });

        assert!(is_new, "rumble: two types are called `{name}` in GraphQL; give one of them another name");
    }
}
