//! Starts the `harness` program, which is the library of this crate.

#[tokio::main]
async fn main() -> std::process::ExitCode {
    harness_cli::run_program(std::env::args().skip(1)).await
}
