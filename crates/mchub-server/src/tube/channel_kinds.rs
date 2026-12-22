//! Which channels are official artists: a permanent, shared lookup result cache in
//! `tube-cache.sqlite` (`tube_channel_kinds`) used by the subscription import review.

use super::cache::TubeCache;
use crate::error::ApiResult;
use mchub_models::TubeImportKind;
use std::collections::HashMap;

/// Outcome recorded for a channel. Channels absent from a result map are still to be looked up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelKindState {
    /// Classified for good. Never `TubeImportKind::Unchecked`.
    Decided(TubeImportKind),
    /// Every attempt failed; not retried until the retry window passes.
    GaveUp,
}

impl TubeCache {
    /// Recorded outcomes for `channel_ids`.
    pub fn get_channel_kinds(
        &self,
        _channel_ids: &[String],
    ) -> ApiResult<HashMap<String, ChannelKindState>> {
        Ok(HashMap::new())
    }
}
