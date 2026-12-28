# Contributing

How to build and test is in the [README](README.md#developing), with a table of
where things live.

## Guidelines

### What belongs where

1. **Libraries before code of our own.** This holds above all for GraphQL,
   protocols and data formats. If a library can't do something, compare the
   alternatives (a setting, another library, a fix upstream) before writing it
   here, and say in a comment why it is here.
2. **`rumble-core` holds only what both languages need.** What only Rust apps
   need is in `rumble`, what only TypeScript needs is in `rumble-wasm`, and the
   macros are in `rumble-derive`.
3. **Rust does the work.** TypeScript keeps the types derived from the Drizzle
   schema and the code that has to touch Drizzle or a JS library. Its other
   types are generated from the Rust structs. Both APIs use the same names and
   behave the same.
4. **Nothing twice.** Make a helper `pub(crate)` or `pub` and use it, instead of
   copying it to another module or crate.

### How code looks

5. **Readability comes first.** A function is a few named steps, returns early
   and stays below 60 lines. A file has one topic. If its opening comment needs
   an "and", it may be two files.
6. **Names and types say what they mean.** No `Inner` or `data`, enums where a
   text has a fixed set of values, and a small type where a tuple needs an
   explanation.
7. **Every field has a reason.** Fields that belong together are a struct. A
   field that doesn't explain itself has a comment of one sentence.
8. **No code in reserve.** Unused code, wrappers that only pass things on and
   options nobody asked for go. Breaking changes are fine when they make things
   simpler; the commit message lists them under "Breaking".

### How it behaves

9. **Easy to use.** Good defaults, named parameters in TypeScript, and nothing
   has to be said twice.
10. **Mistakes show early**, when the schema is built if possible. What is
    ignored silently may have been meant as a restriction.
11. **A fixed bug has a test** that fails without the fix.
