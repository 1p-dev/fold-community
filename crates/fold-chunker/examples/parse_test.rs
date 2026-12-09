/// Standalone test: does tree-sitter-rust OOM on a given file?
/// Run: cargo run -p fold-chunker --example parse_test -- <path>
fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "crates/fold-chunker/src/lib.rs".to_string());

    let content =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("Failed to read {path}: {e}"));
    println!("File: {path}  ({} bytes)", content.len());

    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .expect("Failed to set language");

    // Timeout: 5 seconds
    println!("Parsing with 5s timeout...");
    let start = std::time::Instant::now();
    let timeout = std::time::Duration::from_secs(5);
    let bytes = content.as_bytes();
    let mut progress = |_: &tree_sitter::ParseState| start.elapsed() >= timeout;
    let options = tree_sitter::ParseOptions::new().progress_callback(&mut progress);
    match parser.parse_with_options(
        &mut |i, _| bytes.get(i..).unwrap_or_default(),
        None,
        Some(options),
    ) {
        Some(tree) => {
            let elapsed = start.elapsed();
            println!(
                "OK in {:.2}s: root={} children={}",
                elapsed.as_secs_f64(),
                tree.root_node().kind(),
                tree.root_node().child_count()
            );
        }
        None => {
            let elapsed = start.elapsed();
            println!("FAIL (returned None) after {:.2}s", elapsed.as_secs_f64());
        }
    }
}
