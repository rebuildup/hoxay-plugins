//! Target-session resolution for `rebuildup.mcp` (ADR-0025 §4,
//! contract "Session resolution"). Port of `plugins/mcp/src/session.ts`.
//!
//! Precedence: `--socket` > `--session`/`HERDR_SESSION` >
//! `HERDR_SOCKET_PATH` > default session socket. Pane-scoped env is
//! never consulted.

use hoxay_herdr_client::target::{default_socket_path, session_socket_path};

#[derive(Debug, Clone)]
pub struct SessionTargetOptions {
    pub socket_path: Option<String>,
    pub session: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ResolvedTarget {
    /// Absolute-or-explicit path of the herdr socket to talk to.
    pub socket_path: String,
    /// Named session when selected via `--session`/`HERDR_SESSION`.
    pub session_name: Option<String>,
    /// Which precedence step produced the socket.
    pub resolved_via: &'static str,
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

pub fn resolve_target(options: &SessionTargetOptions) -> ResolvedTarget {
    if let Some(socket) = options.socket_path.as_deref().filter(|s| !s.is_empty()) {
        return ResolvedTarget {
            socket_path: socket.to_string(),
            session_name: None,
            resolved_via: "socket",
        };
    }
    let session = options
        .session
        .clone()
        .or_else(|| env_nonempty("HERDR_SESSION"));
    if let Some(session) = session.filter(|s| !s.is_empty()) {
        return ResolvedTarget {
            socket_path: session_socket_path(&session),
            session_name: Some(session),
            resolved_via: "session",
        };
    }
    if let Some(env_socket) = env_nonempty("HERDR_SOCKET_PATH") {
        return ResolvedTarget {
            socket_path: env_socket,
            session_name: None,
            resolved_via: "env-socket",
        };
    }
    ResolvedTarget {
        socket_path: default_socket_path(),
        session_name: None,
        resolved_via: "default",
    }
}
