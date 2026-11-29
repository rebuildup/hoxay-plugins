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
        // `automations hook` — herdr event-hook entrypoint (#146).
        Some("hook") => automations::hook::run(&args[1..]),
        // `automations tui [open|main]` — interactive TUI surface.
        Some("tui") => automations::tui::run(&args[1..]),
        // Everything else is the herdr-plugins.automations/v1 CLI surface.
        _ => automations::cli::run_cli(&args),
    };
    std::process::exit(code);
}
