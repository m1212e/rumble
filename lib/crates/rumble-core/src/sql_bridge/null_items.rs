//! Lists with null in them, which Toasty 0.12 writes as a row of its items
//! instead of an array. A marker stands for the null until the statement runs.

use toasty_core::driver::operation::TypedValue;
use toasty_core::stmt::Value;

/// No column holds it: the engine has bytes as text.
const NULL_ITEM: &[u8] = b"rumble:null";

/// `value` with markers for the nulls in a list.
pub(crate) fn marked(value: Value) -> Value {
    swap(value, &|item| if item.is_null() { Value::Bytes(NULL_ITEM.into()) } else { item })
}

/// Takes the markers out again.
pub(super) fn unmark(params: &mut [TypedValue]) {
    let is_marker = |item: &Value| matches!(item, Value::Bytes(bytes) if bytes == NULL_ITEM);

    for param in params.iter_mut().filter(|param| matches!(param.value, Value::List(_))) {
        let list = std::mem::replace(&mut param.value, Value::Null);
        param.value = swap(list, &|item| if is_marker(&item) { Value::Null } else { item });
    }
}

fn swap(value: Value, item: &impl Fn(Value) -> Value) -> Value {
    match value {
        Value::List(items) => Value::List(items.into_iter().map(|i| item(swap(i, item))).collect()),
        value => value,
    }
}
