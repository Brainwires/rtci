//! The README's quick start is `examples/browser-data-channel.rs`, which CI compiles; the copy
//! in the README must be the same text, so that what readers paste is what was compiled.

#[test]
fn readme_quick_start_is_the_compiled_example() {
    // Line endings normalised: a Windows checkout may give the files CRLF.
    let readme = include_str!("../../../README.md").replace("\r\n", "\n");
    let example = include_str!("../examples/browser-data-channel.rs").replace("\r\n", "\n");
    assert!(
        readme.contains(&format!("```rust,ignore\n{example}```")),
        "README.md's quick start differs from examples/stream-driver/examples/browser-data-channel.rs: copy the file into the README's block"
    );
}
