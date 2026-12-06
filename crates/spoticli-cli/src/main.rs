use std::io::Write;

fn main() {
    let out = spoticli_cli::run_from_iter(std::env::args());
    if !out.stdout.is_empty() {
        let _ = std::io::stdout().write_all(out.stdout.as_bytes());
    }
    if !out.stderr.is_empty() {
        let _ = std::io::stderr().write_all(out.stderr.as_bytes());
    }
    if out.exit_code != 0 {
        std::process::exit(out.exit_code);
    }
}
