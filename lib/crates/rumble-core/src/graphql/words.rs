//! Names in the forms GraphQL uses.

pub fn plural(name: &str) -> String {
    pluralizer::pluralize(name, 2, false)
}

pub fn singular(name: &str) -> String {
    pluralizer::pluralize(name, 1, false)
}

pub fn upper_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// A Rust name in the case GraphQL uses: `author_id` as `authorId`. Names in
/// camel case stay as they are.
pub fn camel_case(name: &str) -> String {
    let mut words = name.split('_').filter(|word| !word.is_empty());
    let first = words.next().unwrap_or_default().to_owned();
    words.fold(first, |name, word| name + &upper_first(word))
}
