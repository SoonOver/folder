use std::path::PathBuf;

/// Stub navigator; Task 2 replaces this with history and bookmarks.
#[derive(Debug, Clone)]
pub struct Navigator {
    pub current: PathBuf,
}

impl Navigator {
    pub fn new(start: PathBuf) -> Self {
        Self { current: start }
    }
}
