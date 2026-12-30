fn main() -> std::process::ExitCode {
    partyline::cli::main(|problem| eprintln!("{problem}"))
}
