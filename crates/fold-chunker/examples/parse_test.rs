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
    parser.set_timeout_micros(5_000_000);

    println!("Parsing with 5s timeout...");
    let start = std::time::Instant::now();
    match parser.parse(&content, None) {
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
