//! A git tree's review of the agents' changes, as the daemon holds it: what
//! waits for review and the snapshot the review walk reads. The change sets
//! themselves are refs of the tree's repository (see [`crate::changes`]).

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Notify;

use crate::changes::Review;
use crate::state::lock;

pub struct Tree {
    pub path: PathBuf,
    changed: Arc<Notify>,
    state: Mutex<TreeState>,
}

#[derive(Default)]
struct TreeState {
    /// What waits for review; `None` until counted, and without change sets.
    review: Option<Review>,
    /// The snapshot of the work tree the last `dev/review` (or fresh `dev/reviewFile`) took.
    reviewing: Option<String>,
    /// The commit checked out when last looked at.
    head: Option<String>,
}

impl Tree {
    pub fn new(path: PathBuf, changed: Arc<Notify>) -> Self {
        Self {
            path,
            changed,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, TreeState> {
        lock(&self.state)
    }

    pub fn review(&self) -> Option<Review> {
        self.state().review
    }

    pub fn set_review(&self, review: Option<Review>) {
        let mut state = self.state();
        if state.review != review {
            state.review = review;
            self.changed.notify_one();
        }
    }

    pub fn head(&self) -> Option<String> {
        self.state().head.clone()
    }

    pub fn set_head(&self, head: Option<String>) {
        let mut state = self.state();
        if state.head != head {
            state.head = head;
            self.changed.notify_one();
        }
    }

    pub fn reviewing(&self) -> Option<String> {
        self.state().reviewing.clone()
    }

    pub fn set_reviewing(&self, snapshot: String) {
        self.state().reviewing = Some(snapshot);
    }
}
