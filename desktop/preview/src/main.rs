//! Decode one request on the inherited pipes.
#![forbid(unsafe_code)]
mod codec;
mod portrait;

fn main() -> std::process::ExitCode {
    codec::run(std::io::stdin().lock(), std::io::stdout().lock())
}
