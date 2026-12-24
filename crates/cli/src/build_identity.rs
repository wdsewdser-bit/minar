//! Pure staged executable identity probe; never reads the user's profile.

/// Commit or dev stamp captured by `crates/cli/build.rs`.
/// Stored in `OUT_DIR/build_commit.txt` instead of `cargo:rustc-env` so changing the
/// stamp preserves `rustc`'s incremental cache for all other codegen units.
pub(crate) fn compiled_commit() -> &'static str {
    include_str!(concat!(env!("OUT_DIR"), "/build_commit.txt"))
}

pub(crate) fn report(args: &[String]) -> super::CliResult {
    if !args.is_empty() {
        return Err(super::Usage("Usage: harness build-commit".into()).into());
    }
    println!("{}", harness_server::backend_build_commit());
    Ok(())
}
