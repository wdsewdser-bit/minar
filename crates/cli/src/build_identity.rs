//! Pure staged executable identity probe; never reads the user's profile.

pub(crate) fn report(arg: Option<String>) -> super::CliResult {
    if arg.is_some() {
        return Err("Usage: harness build-commit".into());
    }
    println!("{}", harness_server::backend_build_commit());
    Ok(())
}
