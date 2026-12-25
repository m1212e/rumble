//! Random ids, for instances and webhook subscriptions.

const LENGTH: usize = 30;

/// No lookalike characters or accidental words.
/// https://github.com/CyberAP/nanoid-dictionary?tab=readme-ov-file#nolookalikessafe
const ALPHABET: [char; 34] = [
    '6', '7', '8', '9', 'B', 'C', 'D', 'G', 'H', 'J', 'K', 'L', 'M', 'N', 'P', 'Q', 'R', 'T', 'W', 'b', 'c', 'd', 'g',
    'h', 'j', 'k', 'm', 'n', 'p', 'q', 'r', 't', 'w', 'z',
];

/// A new random id.
pub fn random_id() -> String {
    nanoid::nanoid!(LENGTH, &ALPHABET)
}
