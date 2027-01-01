//! Names in the forms GraphQL uses.

pub fn plural(name: &str) -> String {
    counted(name, 2)
}

pub fn singular(name: &str) -> String {
    counted(name, 1)
}

/// The form of a name for `count` things. Only its last word changes: the
/// library knows words like `series`, but not `conferenceSeries`. An acronym
/// at the end (`userID`) is no such word.
fn counted(name: &str, count: isize) -> String {
    let letters: Vec<(usize, char)> = name.char_indices().collect();
    let starts_word = |near: &&[(usize, char)]| {
        let (before, letter, after) = (near[0].1, near[1].1, near[2].1);
        after.is_lowercase() && (before == '_' || (letter.is_uppercase() && !before.is_uppercase()))
    };

    let last = letters.windows(3).rfind(starts_word).map_or(0, |near| near[1].0);
    let (before, word) = name.split_at(last);
    before.to_owned() + &pluralizer::pluralize(word, count, false)
}

pub fn upper_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

pub fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or_else(String::new, |first| first.to_lowercase().collect::<String>() + c.as_str())
}

/// A Rust name in the case GraphQL uses: `author_id` as `authorId`. Names in
/// camel case stay as they are.
pub fn camel_case(name: &str) -> String {
    let mut words = name.split('_').filter(|word| !word.is_empty());
    let first = words.next().unwrap_or_default().to_owned();
    words.fold(first, |name, word| name + &upper_first(word))
}
