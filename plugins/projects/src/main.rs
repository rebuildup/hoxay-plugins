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
        // `projects hook` — herdr event-hook entrypoint.
        Some("hook") => projects::hook::run_hook(),
        // `projects tui <open|main>` / `projects tui-scripts <open|main>` —
        // herdr-plugins.tui/v1 pane entrypoints (registry + scripts).
        Some("tui") => projects::tui::run(&args[1..]),
        Some("tui-scripts") => projects::tui_scripts::run(&args[1..]),
        // Everything else is the herdr-plugins.projects/v1 CLI surface.
        _ => projects::cli::run_cli(&args),
    };
    std::process::exit(code);
}
