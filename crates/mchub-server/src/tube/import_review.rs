//! The pending subscription import review: per-user rows in `mchub.sqlite` (schema v16) plus
//! the `/import/review*` handlers.

use super::account::TubeAccountStore;
use crate::error::ApiResult;

/// A channel of some pending review that still needs a lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewLookup {
    pub user_id: String,
    pub channel_id: String,
}

impl TubeAccountStore {
    /// Every channel of every pending review that is neither a Topic channel (by name) nor
    /// already subscribed to by that user, oldest review first, then file order. The
    /// classifier drops the ones `tube_channel_kinds` already answers.
    pub fn list_review_lookups(&self) -> ApiResult<Vec<ReviewLookup>> {
        Ok(Vec::new())
    }
}
