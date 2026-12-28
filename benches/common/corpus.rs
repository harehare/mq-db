//! The synthetic corpus shared by the benchmarks.

const WORDS: [&str; 20] = [
    "error", "handling", "parser", "index", "query", "markdown", "section", "database", "vector",
    "search", "code", "block", "heading", "table", "rust", "async", "tokio", "lock", "page",
    "storage",
];

/// Deterministic pseudo-random word picker (no `rand` dependency).
pub fn word(seed: &mut u64) -> &'static str {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    WORDS[(*seed >> 33) as usize % WORDS.len()]
}

pub fn doc(i: usize) -> String {
    let mut seed = i as u64 + 1;
    let mut out = format!(
        "---\ntitle: Doc {i}\ntags: [t{}]\n---\n\n# Document {i}\n",
        i % 20
    );
    for s in 0..6 {
        out.push_str(&format!("\n## Section {s} {}\n\n", word(&mut seed)));

        for _ in 0..3 {
            let para: Vec<&str> = (0..40).map(|_| word(&mut seed)).collect();
            out.push_str(&para.join(" "));
            out.push_str("\n\n");
        }

        if s % 2 == 0 {
            out.push_str("```rust\nfn f() {}\n```\n");
        }
    }

    out
}
