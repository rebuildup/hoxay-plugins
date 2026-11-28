fn main() {
    // Rust ignores SIGPIPE at startup, which turns `plugin ... | head`
    // into an EPIPE panic (exit 101 + panic text on stderr). Restore the
    // default disposition so piped consumers terminate quietly, matching
    // the retired TypeScript implementation's behavior.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(|s| s.as_str()) {
        // `secrets tui [main|open|help]` — interactive TUI surface.
        Some("tui") => secrets::tui::run(&args[1..]),
        // Everything else is the herdr-plugins.secrets/v1 CLI surface.
        _ => secrets::cli::run_cli(&args),
    };
    std::process::exit(code);
}
