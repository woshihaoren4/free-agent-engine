//! Host discovery settings and internal errors. Public wire schemas live in fae-agent.
mod control;
mod error;
pub use control::*;
pub use error::*;

pub const DEFAULT_PORT: u16 = 6666;
pub use fae_agent::protocol::MAX_FRAME;
pub(crate) const TUI_SESSION_ROUTE: &str = "/api/0.1.0/tui/session";
pub(crate) const THINKING_QUERY: &str = "thinking=1";
