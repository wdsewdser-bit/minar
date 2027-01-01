//! Count plain-text JSON pairs from standard input, without network or API keys.
//! Example input: [["claude-opus-5-6", "hello, world"]]
use std::io::{self, Read};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let pairs: Vec<(String, String)> = serde_json::from_str(&input)?;
    let counts: Vec<_> =
        pairs.iter().map(|(model, text)| harness_context::tokenizer::estimate_text_tokens(model, text)).collect();
    println!("{}", serde_json::to_string(&counts)?);
    Ok(())
}
