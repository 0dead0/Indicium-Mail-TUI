use serde::{Deserialize, Serialize};

/// IMAP keyword used for spam (RFC 5788 / common `$Junk`).
pub const SPAM_KEYWORD: &str = "$Junk";

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Flag {
    Seen,
    Answered,
    Flagged,
    Deleted,
    Draft,
    Recent,
    Custom(String),
}

impl Flag {
    /// Spam / junk custom keyword flag.
    pub fn spam() -> Self {
        Flag::Custom(SPAM_KEYWORD.to_string())
    }

    pub fn as_imap_str(&self) -> &str {
        match self {
            Flag::Seen => "\\Seen",
            Flag::Answered => "\\Answered",
            Flag::Flagged => "\\Flagged",
            Flag::Deleted => "\\Deleted",
            Flag::Draft => "\\Draft",
            Flag::Recent => "\\Recent",
            Flag::Custom(s) => s.as_str(),
        }
    }
}
