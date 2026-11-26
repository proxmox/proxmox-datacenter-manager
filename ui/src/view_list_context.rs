use std::rc::Rc;

use pwt::state::{SharedState, SharedStateObserver};
use yew::Callback;

use crate::LoadResult;

#[derive(PartialEq, Clone)]
/// Provides a context for updating and listening to changes of the list of views
pub struct ViewListContext {
    state: SharedState<usize>,
    /// The View IDs visible to the session, and the error of the last listing if it failed.
    listing: LoadResult<Rc<Vec<String>>, String>,
}

impl ViewListContext {
    /// Create a new context
    pub fn new() -> Self {
        Self {
            state: SharedState::new(0),
            listing: LoadResult::new(),
        }
    }

    pub fn ids(&self) -> Rc<Vec<String>> {
        self.listing.data.clone().unwrap_or_default()
    }

    pub fn error(&self) -> Option<&str> {
        self.listing.error.as_deref()
    }

    /// Set the result of a listing. A failed one keeps the last IDs.
    pub fn update(&mut self, result: Result<Vec<String>, String>) {
        self.listing.update(result.map(Rc::new));
    }

    /// Drop the IDs of the previous session.
    pub fn clear(&mut self) {
        self.listing.clear();
    }

    /// Add a listener to the view list context
    pub fn add_listener(
        &self,
        cb: impl Into<Callback<SharedState<usize>>>,
    ) -> SharedStateObserver<usize> {
        self.state.add_listener(cb)
    }

    /// Triggers an update of the view list for the main menu
    pub fn update_views(&self) {
        let mut state = self.state.write();
        **state = state.saturating_add(1);
    }
}
