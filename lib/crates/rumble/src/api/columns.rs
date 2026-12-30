//! Columns named by the fields of a model, so the compiler finds a typo.

use toasty::schema::Model;
use toasty::stmt::Path;
use toasty_core::stmt;

use crate::engine::graphql::camel_case;

/// One column of the model `M` or a tuple of them, from its fields:
/// `|u| u.email()` or `|u| (u.id(), u.name())`. Nest tuples for more than
/// twelve, and put a field that holds an embedded type in [`column()`].
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a column of `{M}`",
    note = "wrap a field that holds an embedded type: `rumble::column(u.address())`"
)]
pub trait Columns<M> {
    #[doc(hidden)]
    fn add_to(self, names: &mut Vec<String>);
}

impl<M: Model, T> Columns<M> for Path<M, T> {
    fn add_to(self, names: &mut Vec<String>) {
        let path = stmt::Path::from(self);
        let [index] = path.projection.as_slice() else {
            panic!(
                "rumble: name columns of `{}` itself, not of related models or embedded values",
                std::any::type_name::<M>()
            );
        };

        let schema = M::schema();
        let field = &schema.as_root_unwrap().fields[*index];
        names.push(camel_case(field.name.app.as_deref().unwrap_or_default()));
    }
}

/// A field that holds an embedded type (`#[derive(toasty::Embed)]`), as a column:
/// `|u| (u.id(), rumble::column(u.address()))`.
pub fn column<M: Model, T>(field: impl Into<Path<M, T>>) -> Path<M, T> {
    field.into()
}

macro_rules! tuples {
    ($first:ident $($rest:ident)*) => {
        impl<M, $first: Columns<M>, $($rest: Columns<M>),*> Columns<M> for ($first, $($rest,)*) {
            #[allow(non_snake_case)]
            fn add_to(self, names: &mut Vec<String>) {
                let ($first, $($rest,)*) = self;
                $first.add_to(names);
                $($rest.add_to(names);)*
            }
        }

        tuples!($($rest)*);
    };
    () => {};
}

tuples!(A B C D E F G H I J K L);

/// The names in the API of the columns `pick` picks.
pub(crate) fn names<M: Model, K: Columns<M>>(pick: impl FnOnce(M::Path<M>) -> K) -> Vec<String> {
    let mut names = Vec::new();
    pick(M::new_root_path()).add_to(&mut names);
    names
}
