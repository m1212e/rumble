//! The built-in scalars as Rust types, and their checks as functions for
//! values that don't come in through the API.

use std::fmt;
use std::str::FromStr;

pub use crate::engine::scalars::*;
use serde::{Deserialize, Serialize};
use toasty::schema::{Embed, inventory};

use crate::api::column_scalars::ColumnScalar;
use crate::api::signature::{InputType, OutputType, from_json};
use crate::{Error, Json};

/// A text that was checked, so its field stays private.
macro_rules! checked_text {
    ($(#[$doc:meta])* $name:ident, $normalize:path) => {
        $(#[$doc])*
        ///
        /// As the type of a model's field, clients read and write the column as
        /// this scalar. Values from the database are taken as they are.
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, toasty::Embed)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = Error;

            fn try_from(text: String) -> Result<Self, Error> {
                $normalize(&Json::String(text)).map(Self)
            }
        }

        impl FromStr for $name {
            type Err = Error;

            fn from_str(text: &str) -> Result<Self, Error> {
                text.to_owned().try_into()
            }
        }

        impl From<$name> for String {
            fn from(text: $name) -> Self {
                text.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl OutputType for $name {
            fn type_ref() -> String {
                concat!(stringify!($name), "!").into()
            }

            fn into_json(self) -> Result<Json, Error> {
                Ok(Json::String(self.0))
            }
        }

        impl InputType for $name {
            fn type_ref() -> String {
                <Self as OutputType>::type_ref()
            }

            fn from_json(value: Json) -> Result<Self, Error> {
                from_json(value)
            }
        }

        inventory::submit! {
            ColumnScalar {
                newtype: || Some(<$name as Embed>::id()),
                scalar: |_| built_in().find(|s| s.name == stringify!($name)).expect("it is built in"),
                register: |_| {},
            }
        }
    };
}

checked_text! {
    /// An email address, checked as the HTML standard defines it and in lower
    /// case.
    ///
    /// ```
    /// let email: rumble::EmailAddress = "Ada@Example.org".parse()?;
    /// assert_eq!(email.as_str(), "ada@example.org");
    /// # Ok::<_, rumble::Error>(())
    /// ```
    EmailAddress, normalize_email_address
}

checked_text! {
    /// A phone number that exists by the rules of its country, as E.164:
    /// `+4915123456789`.
    PhoneNumber, normalize_phone_number
}

checked_text! {
    /// A person's name in letters of any script, with its spaces and
    /// apostrophes tidied up.
    PersonName, normalize_person_name
}
