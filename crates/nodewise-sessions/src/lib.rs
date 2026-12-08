//! nodewise-sessions: reads the session files Claude Code saves (`~/.claude/projects/<folder>/*.jsonl`,
//! with the subagents' files beside them) and counts per session, per task and per subagent:
//! tool calls, failed calls, repeated work, tokens and time.

pub mod parse;
pub mod session;
pub mod stats;

use serde::Serialize;

pub use session::{Part, Session, read_session};
pub use stats::{Repeat, Stats, Task};

/// Tokens of API messages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_write: u64,
    pub cache_read: u64,
}

impl Tokens {
    pub fn add(&mut self, o: &Tokens) {
        self.input += o.input;
        self.output += o.output;
        self.cache_write += o.cache_write;
        self.cache_read += o.cache_read;
    }
}
