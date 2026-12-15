//! Stateful in-memory demo Requests store overlapping McHub's playable Jellyfin demo catalog.
//!
//! Enables full interactive exploration of Discover, Search, Movie/TV detail, 4K requests,
//! TV season picking, quota limits, My Requests, Admin Queue, Approve/Decline/Retry/Cancel,
//! and "Watch now" handoff to `/watch/{demo-item-id}` when `MCHUB_DEMO_MODE=true` without
//! an external Seerr server.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use mchub_models::{
    requests_paths, seerr_perm, CreateMediaRequestBody, DiscoverSection, MediaRequestStatus,
    RequestAvailability, RequestBootstrapResponse, RequestCapabilities, RequestCastMember,
    RequestCounts, RequestMediaKind, RequestQuota, RequestQuotaBucket, RequestSeasonInfo,
    RequestSeasonsSelection, RequestServerFeatures, RequestSummary, RequestTitleDetail,
    RequestableTitle, RequestsDiscoverHome, RequestsFilter, RequestsListResponse,
    RequestsPagedTitles,
};

use crate::auth::{self, AuthUser};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

use super::client::{
    seerr_already_requested_error, seerr_forbidden_error, seerr_quota_exceeded_error,
};

const DEMO_PAGE_SIZE: usize = 20;
const DEMO_MEMBER_QUOTA_LIMIT: u32 = 5;
const DEMO_MEMBER_QUOTA_DAYS: u32 = 7;

#[derive(Clone, Debug)]
pub struct DemoArtworkMeta {
    pub title: &'static str,
    pub subtitle: &'static str,
    pub badge: &'static str,
    pub palette_idx: usize,
    pub motif_variant: u64,
    pub is_wide: bool,
    pub is_cast: bool,
}

#[derive(Clone)]
struct DemoSeason {
    season_number: u32,
    name: String,
    episode_count: u32,
    air_date: Option<String>,
    overview: String,
    poster_file: String,
    base_availability: RequestAvailability,
    base_availability_4k: RequestAvailability,
}

#[derive(Clone)]
struct DemoTitle {
    tmdb_id: u64,
    media_type: RequestMediaKind,
    title: String,
    tagline: Option<String>,
    overview: String,
    release_date: Option<String>,
    year: Option<u32>,
    runtime_mins: Option<u32>,
    status_text: Option<String>,
    vote_average: Option<f32>,
    content_rating: Option<String>,
    genres: Vec<String>,
    poster_file: String,
    backdrop_file: String,
    base_availability: RequestAvailability,
    base_availability_4k: RequestAvailability,
    watch_item_id: Option<String>,
    trailer_url: Option<String>,
    seasons: Vec<DemoSeason>,
    cast: Vec<RequestCastMember>,
    sections: Vec<DiscoverSection>,
}

#[derive(Clone)]
struct DemoRequest {
    id: u64,
    media_type: RequestMediaKind,
    tmdb_id: u64,
    status: MediaRequestStatus,
    is_4k: bool,
    seasons: Vec<u32>,
    seerr_user_id: u64,
    mchub_user_id: String,
    requested_by_name: String,
    created_at: String,
    updated_at: Option<String>,
}

struct DemoInner {
    titles: Vec<DemoTitle>,
    requests: Vec<DemoRequest>,
    next_request_id: u64,
}

#[derive(Clone)]
pub struct DemoRequestsStore {
    inner: Arc<Mutex<DemoInner>>,
}

impl Default for DemoRequestsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl DemoRequestsStore {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(seed_demo_inner())),
        }
    }

    pub fn bootstrap(&self, state: &AppState, auth: &AuthUser) -> RequestBootstrapResponse {
        let status = auth::build_seerr_status(&state.config, &auth.session);
        let features = RequestServerFeatures {
            version: Some("3.1.0-demo".to_string()),
            movie_4k_enabled: true,
            series_4k_enabled: true,
            partial_requests_enabled: true,
            enable_special_episodes: false,
            open_in_seerr_url: state.config.jellyseerr_public_url.clone(),
        };

        if !status.connected {
            return RequestBootstrapResponse {
                status,
                seerr_user_id: None,
                capabilities: RequestCapabilities::default(),
                quota: None,
                features,
                counts: None,
            };
        }

        let (seerr_user_id, capabilities) = demo_identity_for_user(auth);
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let quota = compute_demo_quota(&guard.requests, seerr_user_id, &capabilities);
        let counts = if capabilities.can_manage_requests || capabilities.can_view_all_requests {
            Some(compute_demo_counts(&guard.titles, &guard.requests))
        } else {
            None
        };

        RequestBootstrapResponse {
            status,
            seerr_user_id: Some(seerr_user_id),
            capabilities,
            quota: Some(quota),
            features,
            counts,
        }
    }

    pub fn discover_home(&self) -> RequestsDiscoverHome {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let collect = |section: DiscoverSection| -> Vec<RequestableTitle> {
            guard
                .titles
                .iter()
                .filter(|t| t.sections.contains(&section))
                .map(|t| build_card(t, &guard.requests))
                .collect()
        };

        RequestsDiscoverHome {
            trending: collect(DiscoverSection::Trending),
            popular_movies: collect(DiscoverSection::PopularMovies),
            popular_tv: collect(DiscoverSection::PopularTv),
            upcoming_movies: collect(DiscoverSection::UpcomingMovies),
            upcoming_tv: collect(DiscoverSection::UpcomingTv),
        }
    }

    pub fn discover_section(&self, section: DiscoverSection, page: u32) -> RequestsPagedTitles {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let all: Vec<RequestableTitle> = guard
            .titles
            .iter()
            .filter(|t| t.sections.contains(&section))
            .map(|t| build_card(t, &guard.requests))
            .collect();
        paginate_titles(all, page)
    }

    pub fn search(&self, query: &str, page: u32) -> RequestsPagedTitles {
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return RequestsPagedTitles {
                page: page.max(1),
                total_pages: 0,
                total_results: 0,
                results: Vec::new(),
            };
        }
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matches: Vec<RequestableTitle> = guard
            .titles
            .iter()
            .filter(|t| {
                t.title.to_ascii_lowercase().contains(&needle)
                    || t.overview.to_ascii_lowercase().contains(&needle)
                    || t.genres
                        .iter()
                        .any(|g| g.to_ascii_lowercase().contains(&needle))
                    || t.cast
                        .iter()
                        .any(|c| c.name.to_ascii_lowercase().contains(&needle))
            })
            .map(|t| build_card(t, &guard.requests))
            .collect();
        paginate_titles(matches, page)
    }

    pub fn title_detail(
        &self,
        media_type: RequestMediaKind,
        tmdb_id: u64,
        auth: &AuthUser,
    ) -> ApiResult<RequestTitleDetail> {
        let (viewer_id, caps) = demo_identity_for_user(auth);
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let title = guard
            .titles
            .iter()
            .find(|t| t.media_type == media_type && t.tmdb_id == tmdb_id)
            .ok_or_else(|| ApiError::NotFound("Requested title was not found.".to_string()))?;

        let (availability, availability_4k) = compute_title_availability(title, &guard.requests);
        let seasons: Vec<RequestSeasonInfo> = title
            .seasons
            .iter()
            .map(|s| {
                let av = compute_season_availability(title.tmdb_id, s, false, &guard.requests);
                let av_4k = compute_season_availability(title.tmdb_id, s, true, &guard.requests);
                RequestSeasonInfo {
                    season_number: s.season_number,
                    name: s.name.clone(),
                    episode_count: s.episode_count,
                    air_date: s.air_date.clone(),
                    overview: s.overview.clone(),
                    poster_url: Some(requests_paths::image("w342", &s.poster_file)),
                    availability: av,
                    availability_4k: av_4k,
                    requested: is_active_availability(av),
                    requested_4k: is_active_availability(av_4k),
                }
            })
            .collect();

        let requests: Vec<RequestSummary> = guard
            .requests
            .iter()
            .filter(|r| r.media_type == media_type && r.tmdb_id == tmdb_id)
            .filter(|r| caps.can_view_all_requests || r.seerr_user_id == viewer_id)
            .rev()
            .map(|r| build_request_summary(r, title, &guard.requests, viewer_id, &caps))
            .collect();

        let number_of_seasons = if title.media_type == RequestMediaKind::Tv {
            Some(title.seasons.iter().filter(|s| s.season_number > 0).count() as u32)
        } else {
            None
        };
        let number_of_episodes = if title.media_type == RequestMediaKind::Tv {
            Some(
                title
                    .seasons
                    .iter()
                    .filter(|s| s.season_number > 0)
                    .map(|s| s.episode_count)
                    .sum(),
            )
        } else {
            None
        };

        Ok(RequestTitleDetail {
            tmdb_id: title.tmdb_id,
            media_type: title.media_type,
            title: title.title.clone(),
            original_title: None,
            tagline: title.tagline.clone(),
            overview: title.overview.clone(),
            release_date: title.release_date.clone(),
            year: title.year,
            runtime_mins: title.runtime_mins,
            status_text: title.status_text.clone(),
            vote_average: title.vote_average,
            content_rating: title.content_rating.clone(),
            genres: title.genres.clone(),
            poster_url: Some(requests_paths::image("w500", &title.poster_file)),
            backdrop_url: Some(requests_paths::image("w1280", &title.backdrop_file)),
            availability,
            availability_4k,
            watch_item_id: title.watch_item_id.clone(),
            trailer_url: title.trailer_url.clone(),
            number_of_seasons,
            number_of_episodes,
            seasons,
            cast: title.cast.clone(),
            requests,
        })
    }

    pub fn create_request(
        &self,
        auth: &AuthUser,
        body: &CreateMediaRequestBody,
    ) -> ApiResult<RequestSummary> {
        let (seerr_user_id, caps) = demo_identity_for_user(auth);
        if !caps.can_request(body.media_type, body.is_4k) {
            return Err(seerr_forbidden_error());
        }

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        let title = guard
            .titles
            .iter()
            .find(|t| t.media_type == body.media_type && t.tmdb_id == body.tmdb_id)
            .cloned()
            .ok_or_else(|| ApiError::NotFound("Requested title was not found.".to_string()))?;

        let (av_std, av_4k) = compute_title_availability(&title, &guard.requests);
        let target_av = if body.is_4k { av_4k } else { av_std };
        if target_av == RequestAvailability::Blocklisted {
            return Err(ApiError::with_code(
                StatusCode::FORBIDDEN,
                "seerr_forbidden",
                "This title is currently unavailable to request.",
            ));
        }

        let requested_seasons: Vec<u32> = match body.media_type {
            RequestMediaKind::Movie => {
                if is_active_availability(target_av) {
                    return Err(seerr_already_requested_error());
                }
                Vec::new()
            }
            RequestMediaKind::Tv => {
                let valid_numbers: HashSet<u32> = title
                    .seasons
                    .iter()
                    .filter(|s| s.season_number > 0)
                    .map(|s| s.season_number)
                    .collect();

                let candidates: Vec<u32> = match body.seasons.as_ref() {
                    None | Some(RequestSeasonsSelection::All) => title
                        .seasons
                        .iter()
                        .filter(|s| s.season_number > 0)
                        .filter(|s| {
                            !is_active_availability(compute_season_availability(
                                title.tmdb_id,
                                s,
                                body.is_4k,
                                &guard.requests,
                            ))
                        })
                        .map(|s| s.season_number)
                        .collect(),
                    Some(RequestSeasonsSelection::Numbers(nums)) => {
                        let mut uniq: Vec<u32> = nums.clone();
                        uniq.sort_unstable();
                        uniq.dedup();
                        if uniq.is_empty() {
                            return Err(ApiError::BadRequest(
                                "Select at least one season to request.".to_string(),
                            ));
                        }
                        for &n in &uniq {
                            if !valid_numbers.contains(&n) {
                                return Err(ApiError::BadRequest(format!(
                                    "Season {n} is not available to request for this series."
                                )));
                            }
                            if let Some(season) =
                                title.seasons.iter().find(|s| s.season_number == n)
                            {
                                let sav = compute_season_availability(
                                    title.tmdb_id,
                                    season,
                                    body.is_4k,
                                    &guard.requests,
                                );
                                if is_active_availability(sav) {
                                    return Err(seerr_already_requested_error());
                                }
                            }
                        }
                        uniq
                    }
                };

                if candidates.is_empty() {
                    return Err(seerr_already_requested_error());
                }
                candidates
            }
        };

        let quota = compute_demo_quota(&guard.requests, seerr_user_id, &caps);
        let bucket = match body.media_type {
            RequestMediaKind::Movie => &quota.movie,
            RequestMediaKind::Tv => &quota.tv,
        };
        if !caps.is_admin && bucket.restricted {
            return Err(seerr_quota_exceeded_error());
        }

        let auto_approve = match (body.media_type, body.is_4k) {
            (RequestMediaKind::Movie, false) => caps.can_auto_approve_movie,
            (RequestMediaKind::Tv, false) => caps.can_auto_approve_tv,
            (RequestMediaKind::Movie, true) => caps.can_auto_approve_4k_movie,
            (RequestMediaKind::Tv, true) => caps.can_auto_approve_4k_tv,
        };
        let status = if auto_approve {
            MediaRequestStatus::Approved
        } else {
            MediaRequestStatus::Pending
        };

        const MAX_DEMO_REQUESTS: usize = 500;
        if guard.requests.len() >= MAX_DEMO_REQUESTS {
            if let Some(evict_idx) = guard.requests.iter().position(|r| {
                matches!(
                    r.status,
                    MediaRequestStatus::Declined
                        | MediaRequestStatus::Completed
                        | MediaRequestStatus::Failed
                )
            }) {
                guard.requests.remove(evict_idx);
            } else {
                guard.requests.remove(0);
            }
        }

        let id = guard.next_request_id;
        guard.next_request_id += 1;
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let record = DemoRequest {
            id,
            media_type: body.media_type,
            tmdb_id: body.tmdb_id,
            status,
            is_4k: body.is_4k,
            seasons: requested_seasons,
            seerr_user_id,
            mchub_user_id: auth.session.user.id.clone(),
            requested_by_name: auth.session.user.display_name.clone(),
            created_at: now,
            updated_at: None,
        };
        guard.requests.push(record.clone());
        Ok(build_request_summary(
            &record,
            &title,
            &guard.requests,
            seerr_user_id,
            &caps,
        ))
    }

    pub fn my_requests(
        &self,
        auth: &AuthUser,
        filter: RequestsFilter,
        page: u32,
    ) -> RequestsListResponse {
        let (seerr_user_id, caps) = demo_identity_for_user(auth);
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rows = collect_filtered_requests(
            &guard.titles,
            &guard.requests,
            Some(seerr_user_id),
            filter,
            seerr_user_id,
            &caps,
        );
        paginate_requests(rows, page)
    }

    pub fn queue(
        &self,
        auth: &AuthUser,
        filter: RequestsFilter,
        page: u32,
    ) -> ApiResult<RequestsListResponse> {
        let (seerr_user_id, caps) = demo_identity_for_user(auth);
        if !caps.can_manage_requests && !caps.can_view_all_requests {
            return Err(seerr_forbidden_error());
        }
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rows = collect_filtered_requests(
            &guard.titles,
            &guard.requests,
            None,
            filter,
            seerr_user_id,
            &caps,
        );
        Ok(paginate_requests(rows, page))
    }

    pub fn delete_request(
        &self,
        request_id: u64,
        auth: &AuthUser,
    ) -> ApiResult<(RequestMediaKind, u64)> {
        let (seerr_user_id, caps) = demo_identity_for_user(auth);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let idx = guard
            .requests
            .iter()
            .position(|r| r.id == request_id)
            .ok_or_else(|| ApiError::NotFound("Request not found.".to_string()))?;
        let target = &guard.requests[idx];
        let is_owner_pending =
            target.seerr_user_id == seerr_user_id && target.status == MediaRequestStatus::Pending;
        if !caps.can_manage_requests && !is_owner_pending {
            return Err(seerr_forbidden_error());
        }
        let removed = guard.requests.remove(idx);
        Ok((removed.media_type, removed.tmdb_id))
    }

    pub fn approve_request(&self, request_id: u64, auth: &AuthUser) -> ApiResult<RequestSummary> {
        self.transition_request(
            request_id,
            auth,
            MediaRequestStatus::Pending,
            MediaRequestStatus::Approved,
        )
    }

    pub fn decline_request(&self, request_id: u64, auth: &AuthUser) -> ApiResult<RequestSummary> {
        self.transition_request(
            request_id,
            auth,
            MediaRequestStatus::Pending,
            MediaRequestStatus::Declined,
        )
    }

    pub fn retry_request(&self, request_id: u64, auth: &AuthUser) -> ApiResult<RequestSummary> {
        self.transition_request(
            request_id,
            auth,
            MediaRequestStatus::Failed,
            MediaRequestStatus::Approved,
        )
    }

    fn transition_request(
        &self,
        request_id: u64,
        auth: &AuthUser,
        expected_status: MediaRequestStatus,
        next_status: MediaRequestStatus,
    ) -> ApiResult<RequestSummary> {
        let (seerr_user_id, caps) = demo_identity_for_user(auth);
        if !caps.can_manage_requests {
            return Err(seerr_forbidden_error());
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let idx = guard
            .requests
            .iter()
            .position(|r| r.id == request_id)
            .ok_or_else(|| ApiError::NotFound("Request not found.".to_string()))?;
        if guard.requests[idx].status != expected_status {
            return Err(ApiError::BadRequest(format!(
                "Cannot transition request from {} status.",
                guard.requests[idx].status.label()
            )));
        }
        let (media_type, tmdb_id) = (guard.requests[idx].media_type, guard.requests[idx].tmdb_id);
        let title = guard
            .titles
            .iter()
            .find(|t| t.media_type == media_type && t.tmdb_id == tmdb_id)
            .cloned()
            .ok_or_else(|| ApiError::NotFound("Requested title was not found.".to_string()))?;
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        guard.requests[idx].status = next_status;
        guard.requests[idx].updated_at = Some(now);
        let updated = guard.requests[idx].clone();
        Ok(build_request_summary(
            &updated,
            &title,
            &guard.requests,
            seerr_user_id,
            &caps,
        ))
    }
}

fn demo_identity_for_user(auth: &AuthUser) -> (u64, RequestCapabilities) {
    let user = &auth.session.user;
    let id = match user.id.as_str() {
        "demo-admin" => 1,
        "demo-alex" => 2,
        "demo-sam" => 3,
        other => {
            let hash = other.bytes().fold(10u64, |acc, b| {
                acc.wrapping_mul(31).wrapping_add(u64::from(b))
            });
            10 + (hash % 10_000)
        }
    };
    let mask = if user.is_admin {
        seerr_perm::ADMIN
    } else {
        seerr_perm::REQUEST
            | seerr_perm::REQUEST_4K
            | seerr_perm::REQUEST_MOVIE
            | seerr_perm::REQUEST_TV
            | seerr_perm::REQUEST_4K_MOVIE
            | seerr_perm::REQUEST_4K_TV
    };
    (id, RequestCapabilities::from_seerr_bitmask(mask))
}

fn is_active_availability(av: RequestAvailability) -> bool {
    matches!(
        av,
        RequestAvailability::Pending
            | RequestAvailability::Processing
            | RequestAvailability::PartiallyAvailable
            | RequestAvailability::Available
    )
}

fn compute_season_availability(
    tmdb_id: u64,
    season: &DemoSeason,
    is_4k: bool,
    requests: &[DemoRequest],
) -> RequestAvailability {
    let base = if is_4k {
        season.base_availability_4k
    } else {
        season.base_availability
    };
    if matches!(
        base,
        RequestAvailability::Available | RequestAvailability::Blocklisted
    ) {
        return base;
    }

    let mut derived = base;
    for req in requests {
        if req.media_type != RequestMediaKind::Tv
            || req.tmdb_id != tmdb_id
            || req.is_4k != is_4k
            || !req.seasons.contains(&season.season_number)
        {
            continue;
        }
        match req.status {
            MediaRequestStatus::Completed => return RequestAvailability::Available,
            MediaRequestStatus::Approved => derived = RequestAvailability::Processing,
            MediaRequestStatus::Pending if derived != RequestAvailability::Processing => {
                derived = RequestAvailability::Pending;
            }
            _ => {}
        }
    }
    derived
}

fn compute_title_availability(
    title: &DemoTitle,
    requests: &[DemoRequest],
) -> (RequestAvailability, RequestAvailability) {
    match title.media_type {
        RequestMediaKind::Movie => (
            compute_movie_tier(title, false, requests),
            compute_movie_tier(title, true, requests),
        ),
        RequestMediaKind::Tv => (
            compute_tv_tier(title, false, requests),
            compute_tv_tier(title, true, requests),
        ),
    }
}

fn compute_movie_tier(
    title: &DemoTitle,
    is_4k: bool,
    requests: &[DemoRequest],
) -> RequestAvailability {
    let base = if is_4k {
        title.base_availability_4k
    } else {
        title.base_availability
    };
    if matches!(
        base,
        RequestAvailability::Available | RequestAvailability::Blocklisted
    ) {
        return base;
    }
    let mut derived = base;
    for req in requests {
        if req.media_type != RequestMediaKind::Movie
            || req.tmdb_id != title.tmdb_id
            || req.is_4k != is_4k
        {
            continue;
        }
        match req.status {
            MediaRequestStatus::Completed => return RequestAvailability::Available,
            MediaRequestStatus::Approved => derived = RequestAvailability::Processing,
            MediaRequestStatus::Pending if derived != RequestAvailability::Processing => {
                derived = RequestAvailability::Pending;
            }
            _ => {}
        }
    }
    derived
}

fn compute_tv_tier(
    title: &DemoTitle,
    is_4k: bool,
    requests: &[DemoRequest],
) -> RequestAvailability {
    let base = if is_4k {
        title.base_availability_4k
    } else {
        title.base_availability
    };
    if base == RequestAvailability::Blocklisted {
        return RequestAvailability::Blocklisted;
    }
    let regular: Vec<RequestAvailability> = title
        .seasons
        .iter()
        .filter(|s| s.season_number > 0)
        .map(|s| compute_season_availability(title.tmdb_id, s, is_4k, requests))
        .collect();
    if regular.is_empty() {
        return base;
    }
    let available_count = regular
        .iter()
        .filter(|&&a| a == RequestAvailability::Available)
        .count();
    if available_count == regular.len() {
        RequestAvailability::Available
    } else if available_count > 0 {
        RequestAvailability::PartiallyAvailable
    } else if regular.contains(&RequestAvailability::Processing) {
        RequestAvailability::Processing
    } else if regular.contains(&RequestAvailability::Pending) {
        RequestAvailability::Pending
    } else {
        RequestAvailability::Unknown
    }
}

fn compute_demo_quota(
    requests: &[DemoRequest],
    seerr_user_id: u64,
    caps: &RequestCapabilities,
) -> RequestQuota {
    let count_kind = |kind: RequestMediaKind| -> u32 {
        requests
            .iter()
            .filter(|r| {
                r.seerr_user_id == seerr_user_id
                    && r.media_type == kind
                    && r.status != MediaRequestStatus::Declined
            })
            .count() as u32
    };
    let movie_used = count_kind(RequestMediaKind::Movie);
    let tv_used = count_kind(RequestMediaKind::Tv);

    let make_bucket = |used: u32| -> RequestQuotaBucket {
        if caps.is_admin {
            RequestQuotaBucket {
                days: None,
                limit: None,
                used,
                remaining: None,
                restricted: false,
            }
        } else {
            let remaining = DEMO_MEMBER_QUOTA_LIMIT.saturating_sub(used);
            RequestQuotaBucket {
                days: Some(DEMO_MEMBER_QUOTA_DAYS),
                limit: Some(DEMO_MEMBER_QUOTA_LIMIT),
                used,
                remaining: Some(remaining),
                restricted: remaining == 0,
            }
        }
    };

    RequestQuota {
        movie: make_bucket(movie_used),
        tv: make_bucket(tv_used),
    }
}

fn compute_demo_counts(titles: &[DemoTitle], requests: &[DemoRequest]) -> RequestCounts {
    let mut counts = RequestCounts {
        total: requests.len() as u64,
        ..RequestCounts::default()
    };
    for req in requests {
        let av = titles
            .iter()
            .find(|t| t.media_type == req.media_type && t.tmdb_id == req.tmdb_id)
            .map(|t| {
                let (std_av, uhd_av) = compute_title_availability(t, requests);
                if req.is_4k {
                    uhd_av
                } else {
                    std_av
                }
            })
            .unwrap_or(RequestAvailability::Unknown);

        match req.status {
            MediaRequestStatus::Pending => counts.pending += 1,
            MediaRequestStatus::Approved => {
                counts.approved += 1;
                if av == RequestAvailability::Available {
                    counts.available += 1;
                } else {
                    counts.processing += 1;
                }
            }
            MediaRequestStatus::Completed => {
                counts.approved += 1;
                counts.available += 1;
            }
            MediaRequestStatus::Declined => counts.declined += 1,
            MediaRequestStatus::Failed => counts.failed += 1,
            MediaRequestStatus::Unknown => {}
        }
    }
    counts
}

fn build_card(title: &DemoTitle, requests: &[DemoRequest]) -> RequestableTitle {
    let (availability, availability_4k) = compute_title_availability(title, requests);
    RequestableTitle {
        tmdb_id: title.tmdb_id,
        media_type: title.media_type,
        title: title.title.clone(),
        original_title: None,
        overview: title.overview.clone(),
        release_date: title.release_date.clone(),
        year: title.year,
        vote_average: title.vote_average,
        poster_url: Some(requests_paths::image("w342", &title.poster_file)),
        backdrop_url: Some(requests_paths::image("w780", &title.backdrop_file)),
        availability,
        availability_4k,
        watch_item_id: title.watch_item_id.clone(),
    }
}

fn build_request_summary(
    req: &DemoRequest,
    title: &DemoTitle,
    all_requests: &[DemoRequest],
    viewer_seerr_id: u64,
    viewer_caps: &RequestCapabilities,
) -> RequestSummary {
    let (av_std, av_4k) = compute_title_availability(title, all_requests);
    let availability = if req.is_4k { av_4k } else { av_std };
    let is_owner = req.seerr_user_id == viewer_seerr_id;
    let can_manage = viewer_caps.can_manage_requests;

    RequestSummary {
        id: req.id,
        media_type: req.media_type,
        tmdb_id: req.tmdb_id,
        title: title.title.clone(),
        year: title.year,
        poster_url: Some(requests_paths::image("w342", &title.poster_file)),
        status: req.status,
        availability,
        is_4k: req.is_4k,
        seasons: req.seasons.clone(),
        requested_by_name: req.requested_by_name.clone(),
        requested_by_user_id: Some(req.mchub_user_id.clone()),
        requested_by_avatar_url: None,
        created_at: req.created_at.clone(),
        updated_at: req.updated_at.clone(),
        watch_item_id: if req.is_4k {
            None
        } else {
            title.watch_item_id.clone()
        },
        can_cancel: is_owner && req.status == MediaRequestStatus::Pending,
        can_approve: can_manage && req.status == MediaRequestStatus::Pending,
        can_decline: can_manage && req.status == MediaRequestStatus::Pending,
        can_delete: can_manage,
        can_retry: can_manage && req.status == MediaRequestStatus::Failed,
    }
}

fn collect_filtered_requests(
    titles: &[DemoTitle],
    requests: &[DemoRequest],
    only_seerr_user_id: Option<u64>,
    filter: RequestsFilter,
    viewer_seerr_id: u64,
    viewer_caps: &RequestCapabilities,
) -> Vec<RequestSummary> {
    requests
        .iter()
        .rev()
        .filter(|r| only_seerr_user_id.is_none_or(|uid| r.seerr_user_id == uid))
        .filter_map(|r| {
            let title = titles
                .iter()
                .find(|t| t.media_type == r.media_type && t.tmdb_id == r.tmdb_id)?;
            let summary = build_request_summary(r, title, requests, viewer_seerr_id, viewer_caps);
            let matches_filter = match filter {
                RequestsFilter::All => true,
                RequestsFilter::Pending => summary.status == MediaRequestStatus::Pending,
                RequestsFilter::Approved => summary.status == MediaRequestStatus::Approved,
                RequestsFilter::Processing => {
                    summary.status == MediaRequestStatus::Approved
                        && summary.availability != RequestAvailability::Available
                }
                RequestsFilter::Available => summary.availability == RequestAvailability::Available,
                RequestsFilter::Unavailable => {
                    summary.availability != RequestAvailability::Available
                }
                RequestsFilter::Declined => summary.status == MediaRequestStatus::Declined,
                RequestsFilter::Failed => summary.status == MediaRequestStatus::Failed,
                RequestsFilter::Completed => summary.status == MediaRequestStatus::Completed,
            };
            matches_filter.then_some(summary)
        })
        .collect()
}

fn paginate_titles(all: Vec<RequestableTitle>, page: u32) -> RequestsPagedTitles {
    let page = page.max(1);
    let total_results = all.len() as u64;
    let total_pages = if all.is_empty() {
        0
    } else {
        all.len().div_ceil(DEMO_PAGE_SIZE) as u32
    };
    let start = ((page - 1) as usize).saturating_mul(DEMO_PAGE_SIZE);
    let results = if start >= all.len() {
        Vec::new()
    } else {
        all.into_iter().skip(start).take(DEMO_PAGE_SIZE).collect()
    };
    RequestsPagedTitles {
        page,
        total_pages,
        total_results,
        results,
    }
}

fn paginate_requests(all: Vec<RequestSummary>, page: u32) -> RequestsListResponse {
    let page = page.max(1);
    let total_results = all.len() as u64;
    let total_pages = if all.is_empty() {
        0
    } else {
        all.len().div_ceil(DEMO_PAGE_SIZE) as u32
    };
    let start = ((page - 1) as usize).saturating_mul(DEMO_PAGE_SIZE);
    let results = if start >= all.len() {
        Vec::new()
    } else {
        all.into_iter().skip(start).take(DEMO_PAGE_SIZE).collect()
    };
    RequestsListResponse {
        page,
        total_pages,
        total_results,
        results,
    }
}

/// Demo cast carry no portrait (the `file` stem still resolves in `image.rs`),
/// so the tile shows the same initials fallback as the Library title page.
fn cast(id: u64, name: &str, character: &str, _portrait_file: &str) -> RequestCastMember {
    RequestCastMember {
        id,
        name: name.to_string(),
        character: Some(character.to_string()),
        profile_url: None,
    }
}

/// Deterministic artwork metadata lookup used by `image.rs` when serving demo SVGs.
pub fn demo_artwork_meta(stem: &str) -> Option<DemoArtworkMeta> {
    let is_backdrop = stem.ends_with("_bd");
    let is_cast = stem.starts_with("cast_");
    let base = stem.strip_suffix("_bd").unwrap_or(stem);

    if is_cast {
        let label = match base {
            "cast_chalamet" => "Timothee Chalamet",
            "cast_zendaya" => "Zendaya",
            "cast_pattinson" => "Robert Pattinson",
            "cast_scott" => "Adam Scott",
            "cast_lower" => "Britt Lower",
            "cast_ferguson" => "Rebecca Ferguson",
            "cast_luna" => "Diego Luna",
            "cast_sanada" => "Hiroyuki Sanada",
            "cast_oldman" => "Gary Oldman",
            "cast_purnell" => "Ella Purnell",
            "cast_nyongo" => "Lupita Nyongo",
            "cast_jordan" => "Michael B. Jordan",
            "cast_gosling" => "Ryan Gosling",
            "cast_see" => "Rhea Seehorn",
            "cast_wyle" => "Noah Wyle",
            _ => return None,
        };
        let seed = base.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |a, b| {
            (a ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        });
        return Some(DemoArtworkMeta {
            title: label,
            subtitle: "CAST",
            badge: "CAST",
            palette_idx: (seed as usize) % 7,
            motif_variant: (seed >> 8) % 6,
            is_wide: false,
            is_cast: true,
        });
    }

    let (title, subtitle, badge, palette_idx, motif_variant) = match base {
        "demo_dune2" => ("Dune: Part Two", "2024", "4K", 2, 0),
        "demo_wildrobot" => ("The Wild Robot", "2024", "HD", 6, 3),
        "demo_interstellar" => ("Interstellar", "2014", "4K", 0, 5),
        "demo_conclave" => ("Conclave", "2024", "HD", 3, 1),
        "demo_arrival" => ("Arrival", "2016", "4K", 4, 2),
        "demo_blade2049" => ("Blade Runner 2049", "2017", "4K", 5, 4),
        "demo_mickey17" => ("Mickey 17", "2025", "MOVIE", 4, 5),
        "demo_gorge" => ("The Gorge", "2025", "MOVIE", 1, 4),
        "demo_sinners" => ("Sinners", "2025", "4K", 3, 0),
        "demo_28years" => ("28 Years Later", "2025", "UPCOMING", 3, 2),
        "demo_hailmary" => ("Project Hail Mary", "2026", "UPCOMING", 0, 2),
        "demo_ff_steps" => ("Fantastic Four", "2025", "BLOCKED", 4, 3),
        "demo_severance" | "demo_sev_s1" | "demo_sev_s2" | "demo_sev_s3" => {
            ("Severance", "2022", "SERIES", 0, 1)
        }
        "demo_silo" | "demo_silo_s1" | "demo_silo_s2" | "demo_silo_s3" => {
            ("Silo", "2023", "SERIES", 1, 5)
        }
        "demo_andor" | "demo_andor_s1" | "demo_andor_s2" => ("Andor", "2022", "SERIES", 3, 4),
        "demo_shogun" | "demo_shogun_s1" | "demo_shogun_s2" => ("Shogun", "2024", "SERIES", 2, 3),
        "demo_slowhorses" => ("Slow Horses", "2022", "SERIES", 4, 2),
        "demo_fallout" | "demo_fallout_s1" | "demo_fallout_s2" => {
            ("Fallout", "2024", "SERIES", 6, 0)
        }
        "demo_pluribus" => ("Pluribus", "2025", "SERIES", 5, 1),
        "demo_pitt" => ("The Pitt", "2025", "SERIES", 1, 2),
        "demo_alien_earth" => ("Alien: Earth", "2025", "SERIES", 6, 4),
        _ => return None,
    };

    Some(DemoArtworkMeta {
        title,
        subtitle,
        badge,
        palette_idx,
        motif_variant,
        is_wide: is_backdrop,
        is_cast: false,
    })
}

fn seed_demo_inner() -> DemoInner {
    let now = Utc::now();
    let ts = |hours_ago: i64| -> String {
        (now - ChronoDuration::hours(hours_ago)).to_rfc3339_opts(SecondsFormat::Millis, true)
    };

    let titles = vec![
        // ---- Playable Movies overlapping jellyfin::demo_catalog ----
        DemoTitle {
            tmdb_id: 693134,
            media_type: RequestMediaKind::Movie,
            title: "Dune: Part Two".to_string(),
            tagline: Some("Long live the fighters.".to_string()),
            overview: "Paul Atreides unites with Chani and the Fremen while seeking revenge against the conspirators who destroyed his family.".to_string(),
            release_date: Some("2024-02-27".to_string()),
            year: Some(2024),
            runtime_mins: Some(166),
            status_text: Some("Released".to_string()),
            vote_average: Some(8.3),
            content_rating: Some("PG-13".to_string()),
            genres: vec!["Science Fiction".to_string(), "Adventure".to_string()],
            poster_file: "demo_dune2.jpg".to_string(),
            backdrop_file: "demo_dune2_bd.jpg".to_string(),
            base_availability: RequestAvailability::Available,
            base_availability_4k: RequestAvailability::Available,
            watch_item_id: Some("demo-movie-dune2".to_string()),
            trailer_url: Some("https://www.youtube.com/watch?v=Way9Dexny3w".to_string()),
            seasons: Vec::new(),
            cast: vec![
                cast(1190668, "Timothee Chalamet", "Paul Atreides", "cast_chalamet.jpg"),
                cast(505710, "Zendaya", "Chani", "cast_zendaya.jpg"),
                cast(933238, "Rebecca Ferguson", "Lady Jessica", "cast_ferguson.jpg"),
            ],
            sections: vec![DiscoverSection::Trending, DiscoverSection::PopularMovies],
        },
        DemoTitle {
            tmdb_id: 1184918,
            media_type: RequestMediaKind::Movie,
            title: "The Wild Robot".to_string(),
            tagline: Some("Discover your true nature.".to_string()),
            overview: "Shipwrecked on an uninhabited island, an intelligent robot adapts to the harsh surroundings and raises an orphaned gosling.".to_string(),
            release_date: Some("2024-09-12".to_string()),
            year: Some(2024),
            runtime_mins: Some(102),
            status_text: Some("Released".to_string()),
            vote_average: Some(8.4),
            content_rating: Some("PG".to_string()),
            genres: vec!["Animation".to_string(), "Science Fiction".to_string(), "Family".to_string()],
            poster_file: "demo_wildrobot.jpg".to_string(),
            backdrop_file: "demo_wildrobot_bd.jpg".to_string(),
            base_availability: RequestAvailability::Available,
            base_availability_4k: RequestAvailability::Unknown,
            watch_item_id: Some("demo-movie-wildrobot".to_string()),
            trailer_url: Some("https://www.youtube.com/watch?v=67vbA5ZJdKQ".to_string()),
            seasons: Vec::new(),
            cast: vec![cast(1267329, "Lupita Nyongo", "Roz (voice)", "cast_nyongo.jpg")],
            sections: vec![DiscoverSection::PopularMovies],
        },
        DemoTitle {
            tmdb_id: 157336,
            media_type: RequestMediaKind::Movie,
            title: "Interstellar".to_string(),
            tagline: Some("Mankind was born on Earth. It was never meant to die here.".to_string()),
            overview: "A team of explorers travels through a wormhole in space in an attempt to ensure humanity's survival.".to_string(),
            release_date: Some("2014-11-05".to_string()),
            year: Some(2014),
            runtime_mins: Some(169),
            status_text: Some("Released".to_string()),
            vote_average: Some(8.7),
            content_rating: Some("PG-13".to_string()),
            genres: vec!["Adventure".to_string(), "Drama".to_string(), "Science Fiction".to_string()],
            poster_file: "demo_interstellar.jpg".to_string(),
            backdrop_file: "demo_interstellar_bd.jpg".to_string(),
            base_availability: RequestAvailability::Available,
            base_availability_4k: RequestAvailability::Unknown,
            watch_item_id: Some("demo-movie-interstellar".to_string()),
            trailer_url: Some("https://www.youtube.com/watch?v=zSWdZVtXT7E".to_string()),
            seasons: Vec::new(),
            cast: Vec::new(),
            sections: vec![DiscoverSection::PopularMovies],
        },
        DemoTitle {
            tmdb_id: 974576,
            media_type: RequestMediaKind::Movie,
            title: "Conclave".to_string(),
            tagline: Some("What happens behind these doors will change everything.".to_string()),
            overview: "Cardinal Lawrence is tasked with running one of the world's most secretive and ancient events following the unexpected death of the Pope.".to_string(),
            release_date: Some("2024-10-25".to_string()),
            year: Some(2024),
            runtime_mins: Some(120),
            status_text: Some("Released".to_string()),
            vote_average: Some(7.7),
            content_rating: Some("PG".to_string()),
            genres: vec!["Drama".to_string(), "Thriller".to_string()],
            poster_file: "demo_conclave.jpg".to_string(),
            backdrop_file: "demo_conclave_bd.jpg".to_string(),
            base_availability: RequestAvailability::Available,
            base_availability_4k: RequestAvailability::Unknown,
            watch_item_id: Some("demo-movie-conclave".to_string()),
            trailer_url: Some("https://www.youtube.com/watch?v=JX9jasdi3ic".to_string()),
            seasons: Vec::new(),
            cast: Vec::new(),
            sections: vec![DiscoverSection::PopularMovies],
        },
        DemoTitle {
            tmdb_id: 329865,
            media_type: RequestMediaKind::Movie,
            title: "Arrival".to_string(),
            tagline: Some("Why are they here.".to_string()),
            overview: "A linguist works with the military to communicate with extraterrestrial lifeforms after twelve mysterious spacecraft appear around the world.".to_string(),
            release_date: Some("2016-11-10".to_string()),
            year: Some(2016),
            runtime_mins: Some(116),
            status_text: Some("Released".to_string()),
            vote_average: Some(7.9),
            content_rating: Some("PG-13".to_string()),
            genres: vec!["Drama".to_string(), "Science Fiction".to_string(), "Mystery".to_string()],
            poster_file: "demo_arrival.jpg".to_string(),
            backdrop_file: "demo_arrival_bd.jpg".to_string(),
            base_availability: RequestAvailability::Available,
            base_availability_4k: RequestAvailability::Available,
            watch_item_id: Some("demo-movie-arrival".to_string()),
            trailer_url: Some("https://www.youtube.com/watch?v=tFMo3UJ4B4g".to_string()),
            seasons: Vec::new(),
            cast: Vec::new(),
            sections: vec![DiscoverSection::PopularMovies],
        },
        DemoTitle {
            tmdb_id: 335984,
            media_type: RequestMediaKind::Movie,
            title: "Blade Runner 2049".to_string(),
            tagline: Some("More human than human.".to_string()),
            overview: "Young Blade Runner K's discovery of a long-buried secret leads him to track down former Blade Runner Rick Deckard.".to_string(),
            release_date: Some("2017-10-04".to_string()),
            year: Some(2017),
            runtime_mins: Some(164),
            status_text: Some("Released".to_string()),
            vote_average: Some(8.0),
            content_rating: Some("R".to_string()),
            genres: vec!["Science Fiction".to_string(), "Drama".to_string()],
            poster_file: "demo_blade2049.jpg".to_string(),
            backdrop_file: "demo_blade2049_bd.jpg".to_string(),
            base_availability: RequestAvailability::Available,
            base_availability_4k: RequestAvailability::Available,
            watch_item_id: Some("demo-movie-blade2049".to_string()),
            trailer_url: Some("https://www.youtube.com/watch?v=gCcx85zbxz4".to_string()),
            seasons: Vec::new(),
            cast: vec![cast(30614, "Ryan Gosling", "Officer K", "cast_gosling.jpg")],
            sections: vec![DiscoverSection::PopularMovies],
        },

        // ---- Pending / Processing / Requestable / Blocklisted Movies ----
        DemoTitle {
            tmdb_id: 696506,
            media_type: RequestMediaKind::Movie,
            title: "Mickey 17".to_string(),
            tagline: Some("He's dying to save mankind.".to_string()),
            overview: "An expendable employee on a human expedition sent to colonize an ice world refuses to let his replacement clone take his place.".to_string(),
            release_date: Some("2025-03-07".to_string()),
            year: Some(2025),
            runtime_mins: Some(137),
            status_text: Some("Released".to_string()),
            vote_average: Some(7.2),
            content_rating: Some("R".to_string()),
            genres: vec!["Science Fiction".to_string(), "Comedy".to_string(), "Adventure".to_string()],
            poster_file: "demo_mickey17.jpg".to_string(),
            backdrop_file: "demo_mickey17_bd.jpg".to_string(),
            base_availability: RequestAvailability::Unknown,
            base_availability_4k: RequestAvailability::Unknown,
            watch_item_id: None,
            trailer_url: Some("https://www.youtube.com/watch?v=osYpGSz_0i4".to_string()),
            seasons: Vec::new(),
            cast: vec![cast(11288, "Robert Pattinson", "Mickey Barnes", "cast_pattinson.jpg")],
            sections: vec![
                DiscoverSection::Trending,
                DiscoverSection::PopularMovies,
                DiscoverSection::UpcomingMovies,
            ],
        },
        DemoTitle {
            tmdb_id: 950396,
            media_type: RequestMediaKind::Movie,
            title: "The Gorge".to_string(),
            tagline: Some("The world's most dangerous secret lies between them.".to_string()),
            overview: "Two highly trained operatives grow close from a distance after being sent to guard opposite sides of a mysterious chasm.".to_string(),
            release_date: Some("2025-02-14".to_string()),
            year: Some(2025),
            runtime_mins: Some(127),
            status_text: Some("Released".to_string()),
            vote_average: Some(7.8),
            content_rating: Some("PG-13".to_string()),
            genres: vec!["Science Fiction".to_string(), "Thriller".to_string(), "Action".to_string()],
            poster_file: "demo_gorge.jpg".to_string(),
            backdrop_file: "demo_gorge_bd.jpg".to_string(),
            base_availability: RequestAvailability::Unknown,
            base_availability_4k: RequestAvailability::Unknown,
            watch_item_id: None,
            trailer_url: Some("https://www.youtube.com/watch?v=rUSdPQGNWjE".to_string()),
            seasons: Vec::new(),
            cast: Vec::new(),
            sections: vec![DiscoverSection::Trending, DiscoverSection::PopularMovies],
        },
        DemoTitle {
            tmdb_id: 1233413,
            media_type: RequestMediaKind::Movie,
            title: "Sinners".to_string(),
            tagline: Some("Dance with the devil.".to_string()),
            overview: "Trying to leave their troubled lives behind, twin brothers return to their hometown to start again, only to discover an even greater evil waiting.".to_string(),
            release_date: Some("2025-04-18".to_string()),
            year: Some(2025),
            runtime_mins: Some(138),
            status_text: Some("Released".to_string()),
            vote_average: Some(7.9),
            content_rating: Some("R".to_string()),
            genres: vec!["Horror".to_string(), "Thriller".to_string(), "Drama".to_string()],
            poster_file: "demo_sinners.jpg".to_string(),
            backdrop_file: "demo_sinners_bd.jpg".to_string(),
            base_availability: RequestAvailability::Unknown,
            base_availability_4k: RequestAvailability::Unknown,
            watch_item_id: None,
            trailer_url: Some("https://www.youtube.com/watch?v=bKGxHflevuk".to_string()),
            seasons: Vec::new(),
            cast: vec![cast(135651, "Michael B. Jordan", "Smoke / Stack", "cast_jordan.jpg")],
            sections: vec![
                DiscoverSection::Trending,
                DiscoverSection::PopularMovies,
                DiscoverSection::UpcomingMovies,
            ],
        },
        DemoTitle {
            tmdb_id: 1100988,
            media_type: RequestMediaKind::Movie,
            title: "28 Years Later".to_string(),
            tagline: Some("Time didn't heal anything.".to_string()),
            overview: "Nearly three decades after the rage virus escaped a biological weapons laboratory, survivors on a heavily defended island venture back to the mainland.".to_string(),
            release_date: Some("2025-06-20".to_string()),
            year: Some(2025),
            runtime_mins: Some(115),
            status_text: Some("Upcoming".to_string()),
            vote_average: Some(7.6),
            content_rating: Some("R".to_string()),
            genres: vec!["Horror".to_string(), "Thriller".to_string(), "Science Fiction".to_string()],
            poster_file: "demo_28years.jpg".to_string(),
            backdrop_file: "demo_28years_bd.jpg".to_string(),
            base_availability: RequestAvailability::Unknown,
            base_availability_4k: RequestAvailability::Unknown,
            watch_item_id: None,
            trailer_url: Some("https://www.youtube.com/watch?v=mcvLKldPM08".to_string()),
            seasons: Vec::new(),
            cast: Vec::new(),
            sections: vec![DiscoverSection::Trending, DiscoverSection::UpcomingMovies],
        },
        DemoTitle {
            tmdb_id: 687163,
            media_type: RequestMediaKind::Movie,
            title: "Project Hail Mary".to_string(),
            tagline: Some("One astronaut. One last chance.".to_string()),
            overview: "A lone science teacher wakes up on a spacecraft light-years from home with no memory of his mission to save a dying sun.".to_string(),
            release_date: Some("2026-03-20".to_string()),
            year: Some(2026),
            runtime_mins: Some(148),
            status_text: Some("Post Production".to_string()),
            vote_average: Some(8.1),
            content_rating: Some("PG-13".to_string()),
            genres: vec!["Science Fiction".to_string(), "Adventure".to_string()],
            poster_file: "demo_hailmary.jpg".to_string(),
            backdrop_file: "demo_hailmary_bd.jpg".to_string(),
            base_availability: RequestAvailability::Unknown,
            base_availability_4k: RequestAvailability::Unknown,
            watch_item_id: None,
            trailer_url: None,
            seasons: Vec::new(),
            cast: vec![cast(30614, "Ryan Gosling", "Ryland Grace", "cast_gosling.jpg")],
            sections: vec![DiscoverSection::UpcomingMovies],
        },
        DemoTitle {
            tmdb_id: 617126,
            media_type: RequestMediaKind::Movie,
            title: "The Fantastic Four: First Steps".to_string(),
            tagline: Some("Prepare for launch.".to_string()),
            overview: "Set against a retro-futuristic 1960s world, Marvel's First Family defends Earth from a cosmic threat.".to_string(),
            release_date: Some("2025-07-25".to_string()),
            year: Some(2025),
            runtime_mins: Some(130),
            status_text: Some("Upcoming".to_string()),
            vote_average: Some(7.4),
            content_rating: Some("PG-13".to_string()),
            genres: vec!["Science Fiction".to_string(), "Action".to_string()],
            poster_file: "demo_ff_steps.jpg".to_string(),
            backdrop_file: "demo_ff_steps_bd.jpg".to_string(),
            base_availability: RequestAvailability::Blocklisted,
            base_availability_4k: RequestAvailability::Blocklisted,
            watch_item_id: None,
            trailer_url: None,
            seasons: Vec::new(),
            cast: Vec::new(),
            sections: vec![DiscoverSection::UpcomingMovies],
        },

        // ---- Playable Multi-Season TV Shows overlapping jellyfin::demo_catalog ----
        DemoTitle {
            tmdb_id: 95396,
            media_type: RequestMediaKind::Tv,
            title: "Severance".to_string(),
            tagline: Some("There's more to work than life.".to_string()),
            overview: "Mark leads a team of office workers whose memories have been surgically divided between their work and personal lives.".to_string(),
            release_date: Some("2022-02-18".to_string()),
            year: Some(2022),
            runtime_mins: Some(50),
            status_text: Some("Returning Series".to_string()),
            vote_average: Some(8.7),
            content_rating: Some("TV-MA".to_string()),
            genres: vec!["Drama".to_string(), "Mystery".to_string(), "Sci-Fi & Fantasy".to_string()],
            poster_file: "demo_severance.jpg".to_string(),
            backdrop_file: "demo_severance_bd.jpg".to_string(),
            base_availability: RequestAvailability::PartiallyAvailable,
            base_availability_4k: RequestAvailability::PartiallyAvailable,
            watch_item_id: Some("demo-show-severance".to_string()),
            trailer_url: Some("https://www.youtube.com/watch?v=xEQP4VVuyrY".to_string()),
            seasons: vec![
                DemoSeason {
                    season_number: 1,
                    name: "Season 1".to_string(),
                    episode_count: 9,
                    air_date: Some("2022-02-18".to_string()),
                    overview: "Mark Scout leads Macrodata Refinement while a mysterious former colleague reaches out on the outside.".to_string(),
                    poster_file: "demo_sev_s1.jpg".to_string(),
                    base_availability: RequestAvailability::Available,
                    base_availability_4k: RequestAvailability::Available,
                },
                DemoSeason {
                    season_number: 2,
                    name: "Season 2".to_string(),
                    episode_count: 10,
                    air_date: Some("2025-01-17".to_string()),
                    overview: "The MDR team confronts the fallout of the Overtime Contingency as Lumon tightens control.".to_string(),
                    poster_file: "demo_sev_s2.jpg".to_string(),
                    base_availability: RequestAvailability::Available,
                    base_availability_4k: RequestAvailability::Unknown,
                },
                DemoSeason {
                    season_number: 3,
                    name: "Season 3".to_string(),
                    episode_count: 10,
                    air_date: Some("2026-09-18".to_string()),
                    overview: "Upcoming third chapter inside Lumon Industries.".to_string(),
                    poster_file: "demo_sev_s3.jpg".to_string(),
                    base_availability: RequestAvailability::Unknown,
                    base_availability_4k: RequestAvailability::Unknown,
                },
            ],
            cast: vec![
                cast(36801, "Adam Scott", "Mark Scout", "cast_scott.jpg"),
                cast(1173068, "Britt Lower", "Helly Riggs", "cast_lower.jpg"),
            ],
            sections: vec![DiscoverSection::Trending, DiscoverSection::PopularTv],
        },
        DemoTitle {
            tmdb_id: 125988,
            media_type: RequestMediaKind::Tv,
            title: "Silo".to_string(),
            tagline: Some("The truth will surface.".to_string()),
            overview: "In a ruined and toxic future, thousands live in a giant silo deep underground with strict rules they believe protect them.".to_string(),
            release_date: Some("2023-05-05".to_string()),
            year: Some(2023),
            runtime_mins: Some(48),
            status_text: Some("Returning Series".to_string()),
            vote_average: Some(8.2),
            content_rating: Some("TV-MA".to_string()),
            genres: vec!["Sci-Fi & Fantasy".to_string(), "Drama".to_string(), "Mystery".to_string()],
            poster_file: "demo_silo.jpg".to_string(),
            backdrop_file: "demo_silo_bd.jpg".to_string(),
            base_availability: RequestAvailability::PartiallyAvailable,
            base_availability_4k: RequestAvailability::PartiallyAvailable,
            watch_item_id: Some("demo-show-silo".to_string()),
            trailer_url: Some("https://www.youtube.com/watch?v=8ZYhuvIv1pA".to_string()),
            seasons: vec![
                DemoSeason {
                    season_number: 1,
                    name: "Season 1".to_string(),
                    episode_count: 10,
                    air_date: Some("2023-05-05".to_string()),
                    overview: "Engineer Juliette Nichols uncovers secrets buried beneath the Pact.".to_string(),
                    poster_file: "demo_silo_s1.jpg".to_string(),
                    base_availability: RequestAvailability::Available,
                    base_availability_4k: RequestAvailability::Available,
                },
                DemoSeason {
                    season_number: 2,
                    name: "Season 2".to_string(),
                    episode_count: 10,
                    air_date: Some("2024-11-15".to_string()),
                    overview: "Rebellion stirs in Silo 18 while Juliette explores a silent neighboring silo.".to_string(),
                    poster_file: "demo_silo_s2.jpg".to_string(),
                    base_availability: RequestAvailability::Unknown,
                    base_availability_4k: RequestAvailability::Unknown,
                },
                DemoSeason {
                    season_number: 3,
                    name: "Season 3".to_string(),
                    episode_count: 10,
                    air_date: Some("2026-04-10".to_string()),
                    overview: "The origins of the silo project come to light.".to_string(),
                    poster_file: "demo_silo_s3.jpg".to_string(),
                    base_availability: RequestAvailability::Unknown,
                    base_availability_4k: RequestAvailability::Unknown,
                },
            ],
            cast: vec![cast(933238, "Rebecca Ferguson", "Juliette Nichols", "cast_ferguson.jpg")],
            sections: vec![DiscoverSection::Trending, DiscoverSection::PopularTv],
        },
        DemoTitle {
            tmdb_id: 83867,
            media_type: RequestMediaKind::Tv,
            title: "Andor".to_string(),
            tagline: Some("The rebellion begins.".to_string()),
            overview: "In an era filled with danger, deception, and intrigue, Cassian Andor embarks on a path that is destined to turn him into a rebel hero.".to_string(),
            release_date: Some("2022-09-21".to_string()),
            year: Some(2022),
            runtime_mins: Some(46),
            status_text: Some("Returning Series".to_string()),
            vote_average: Some(8.5),
            content_rating: Some("TV-14".to_string()),
            genres: vec!["Sci-Fi & Fantasy".to_string(), "Action & Adventure".to_string(), "Drama".to_string()],
            poster_file: "demo_andor.jpg".to_string(),
            backdrop_file: "demo_andor_bd.jpg".to_string(),
            base_availability: RequestAvailability::PartiallyAvailable,
            base_availability_4k: RequestAvailability::PartiallyAvailable,
            watch_item_id: Some("demo-show-andor".to_string()),
            trailer_url: Some("https://www.youtube.com/watch?v=cKOegEuCcfw".to_string()),
            seasons: vec![
                DemoSeason {
                    season_number: 1,
                    name: "Season 1".to_string(),
                    episode_count: 12,
                    air_date: Some("2022-09-21".to_string()),
                    overview: "Cassian Andor is recruited by Luthen Rael as Imperial control tightens.".to_string(),
                    poster_file: "demo_andor_s1.jpg".to_string(),
                    base_availability: RequestAvailability::Available,
                    base_availability_4k: RequestAvailability::Available,
                },
                DemoSeason {
                    season_number: 2,
                    name: "Season 2".to_string(),
                    episode_count: 12,
                    air_date: Some("2025-04-22".to_string()),
                    overview: "Four years leading directly into the battle of Scarif.".to_string(),
                    poster_file: "demo_andor_s2.jpg".to_string(),
                    base_availability: RequestAvailability::Unknown,
                    base_availability_4k: RequestAvailability::Unknown,
                },
            ],
            cast: vec![cast(8688, "Diego Luna", "Cassian Andor", "cast_luna.jpg")],
            sections: vec![DiscoverSection::PopularTv, DiscoverSection::UpcomingTv],
        },
        DemoTitle {
            tmdb_id: 126308,
            media_type: RequestMediaKind::Tv,
            title: "Shogun".to_string(),
            tagline: Some("An epic saga of war, passion, and power.".to_string()),
            overview: "Set in Japan in the year 1600, Lord Yoshii Toranaga fights for his life as his enemies on the Council of Regents unite against him.".to_string(),
            release_date: Some("2024-02-27".to_string()),
            year: Some(2024),
            runtime_mins: Some(58),
            status_text: Some("Returning Series".to_string()),
            vote_average: Some(8.7),
            content_rating: Some("TV-MA".to_string()),
            genres: vec!["Drama".to_string(), "War & Politics".to_string()],
            poster_file: "demo_shogun.jpg".to_string(),
            backdrop_file: "demo_shogun_bd.jpg".to_string(),
            base_availability: RequestAvailability::PartiallyAvailable,
            base_availability_4k: RequestAvailability::PartiallyAvailable,
            watch_item_id: Some("demo-show-shogun".to_string()),
            trailer_url: Some("https://www.youtube.com/watch?v=yAN5uspO_hk".to_string()),
            seasons: vec![
                DemoSeason {
                    season_number: 1,
                    name: "Season 1".to_string(),
                    episode_count: 10,
                    air_date: Some("2024-02-27".to_string()),
                    overview: "Toranaga outmaneuvers the regents with the arrival of an English pilot.".to_string(),
                    poster_file: "demo_shogun_s1.jpg".to_string(),
                    base_availability: RequestAvailability::Available,
                    base_availability_4k: RequestAvailability::Available,
                },
                DemoSeason {
                    season_number: 2,
                    name: "Season 2".to_string(),
                    episode_count: 10,
                    air_date: Some("2026-10-01".to_string()),
                    overview: "Ten years after the events of the first season.".to_string(),
                    poster_file: "demo_shogun_s2.jpg".to_string(),
                    base_availability: RequestAvailability::Unknown,
                    base_availability_4k: RequestAvailability::Unknown,
                },
            ],
            cast: vec![cast(9195, "Hiroyuki Sanada", "Lord Yoshii Toranaga", "cast_sanada.jpg")],
            sections: vec![DiscoverSection::PopularTv],
        },
        DemoTitle {
            tmdb_id: 95480,
            media_type: RequestMediaKind::Tv,
            title: "Slow Horses".to_string(),
            tagline: Some("Not every spy is cut out for the job.".to_string()),
            overview: "A dysfunctional team of British intelligence agents serves in a dumping ground department of MI5 led by the brilliant but irascible Jackson Lamb.".to_string(),
            release_date: Some("2022-04-01".to_string()),
            year: Some(2022),
            runtime_mins: Some(45),
            status_text: Some("Returning Series".to_string()),
            vote_average: Some(8.3),
            content_rating: Some("TV-MA".to_string()),
            genres: vec!["Crime".to_string(), "Drama".to_string(), "Thriller".to_string()],
            poster_file: "demo_slowhorses.jpg".to_string(),
            backdrop_file: "demo_slowhorses_bd.jpg".to_string(),
            base_availability: RequestAvailability::PartiallyAvailable,
            base_availability_4k: RequestAvailability::Unknown,
            watch_item_id: Some("demo-show-slowhorses".to_string()),
            trailer_url: Some("https://www.youtube.com/watch?v=O9ZJChzPn0U".to_string()),
            seasons: (1..=5)
                .map(|n| DemoSeason {
                    season_number: n,
                    name: format!("Season {n}"),
                    episode_count: 6,
                    air_date: Some(format!("{}-09-01", 2021 + n)),
                    overview: format!("Slough House investigation series {n}."),
                    poster_file: "demo_slowhorses.jpg".to_string(),
                    base_availability: if n <= 4 {
                        RequestAvailability::Available
                    } else {
                        RequestAvailability::Unknown
                    },
                    base_availability_4k: RequestAvailability::Unknown,
                })
                .collect(),
            cast: vec![cast(64, "Gary Oldman", "Jackson Lamb", "cast_oldman.jpg")],
            sections: vec![DiscoverSection::PopularTv, DiscoverSection::UpcomingTv],
        },
        DemoTitle {
            tmdb_id: 106379,
            media_type: RequestMediaKind::Tv,
            title: "Fallout".to_string(),
            tagline: Some("The end of the world was just the beginning.".to_string()),
            overview: "In a future post-apocalyptic Los Angeles, citizens must live in underground bunkers to protect themselves from radiation, mutants, and bandits.".to_string(),
            release_date: Some("2024-04-10".to_string()),
            year: Some(2024),
            runtime_mins: Some(55),
            status_text: Some("Returning Series".to_string()),
            vote_average: Some(8.4),
            content_rating: Some("TV-MA".to_string()),
            genres: vec!["Sci-Fi & Fantasy".to_string(), "Action & Adventure".to_string()],
            poster_file: "demo_fallout.jpg".to_string(),
            backdrop_file: "demo_fallout_bd.jpg".to_string(),
            base_availability: RequestAvailability::PartiallyAvailable,
            base_availability_4k: RequestAvailability::PartiallyAvailable,
            watch_item_id: Some("demo-show-fallout".to_string()),
            trailer_url: Some("https://www.youtube.com/watch?v=V-mugKDQDlg".to_string()),
            seasons: vec![
                DemoSeason {
                    season_number: 1,
                    name: "Season 1".to_string(),
                    episode_count: 8,
                    air_date: Some("2024-04-10".to_string()),
                    overview: "Lucy leaves Vault 33 in search of her father across the Wasteland.".to_string(),
                    poster_file: "demo_fallout_s1.jpg".to_string(),
                    base_availability: RequestAvailability::Available,
                    base_availability_4k: RequestAvailability::Available,
                },
                DemoSeason {
                    season_number: 2,
                    name: "Season 2".to_string(),
                    episode_count: 8,
                    air_date: Some("2025-12-17".to_string()),
                    overview: "The journey continues toward New Vegas.".to_string(),
                    poster_file: "demo_fallout_s2.jpg".to_string(),
                    base_availability: RequestAvailability::Unknown,
                    base_availability_4k: RequestAvailability::Unknown,
                },
            ],
            cast: vec![cast(1290466, "Ella Purnell", "Lucy MacLean", "cast_purnell.jpg")],
            sections: vec![DiscoverSection::PopularTv, DiscoverSection::UpcomingTv],
        },

        // ---- Unrequested & Failed TV Shows ----
        DemoTitle {
            tmdb_id: 225171,
            media_type: RequestMediaKind::Tv,
            title: "Pluribus".to_string(),
            tagline: Some("Happiness is contagious.".to_string()),
            overview: "A grounded sci-fi drama set in Albuquerque following the one person seemingly immune to an inexplicable wave of forced contentment.".to_string(),
            release_date: Some("2025-11-07".to_string()),
            year: Some(2025),
            runtime_mins: Some(52),
            status_text: Some("Upcoming".to_string()),
            vote_average: Some(8.5),
            content_rating: Some("TV-MA".to_string()),
            genres: vec!["Drama".to_string(), "Sci-Fi & Fantasy".to_string()],
            poster_file: "demo_pluribus.jpg".to_string(),
            backdrop_file: "demo_pluribus_bd.jpg".to_string(),
            base_availability: RequestAvailability::Unknown,
            base_availability_4k: RequestAvailability::Unknown,
            watch_item_id: None,
            trailer_url: None,
            seasons: vec![DemoSeason {
                season_number: 1,
                name: "Season 1".to_string(),
                episode_count: 9,
                air_date: Some("2025-11-07".to_string()),
                overview: "Debut season from Vince Gilligan.".to_string(),
                poster_file: "demo_pluribus.jpg".to_string(),
                base_availability: RequestAvailability::Unknown,
                base_availability_4k: RequestAvailability::Unknown,
            }],
            cast: vec![cast(62765, "Rhea Seehorn", "Carol Sturka", "cast_see.jpg")],
            sections: vec![DiscoverSection::Trending, DiscoverSection::UpcomingTv],
        },
        DemoTitle {
            tmdb_id: 250307,
            media_type: RequestMediaKind::Tv,
            title: "The Pitt".to_string(),
            tagline: Some("15 hours. One shift.".to_string()),
            overview: "A real-time look at the challenges facing healthcare workers in a modern Pittsburgh emergency department over a single grueling shift.".to_string(),
            release_date: Some("2025-01-09".to_string()),
            year: Some(2025),
            runtime_mins: Some(50),
            status_text: Some("Returning Series".to_string()),
            vote_average: Some(8.6),
            content_rating: Some("TV-MA".to_string()),
            genres: vec!["Drama".to_string()],
            poster_file: "demo_pitt.jpg".to_string(),
            backdrop_file: "demo_pitt_bd.jpg".to_string(),
            base_availability: RequestAvailability::Unknown,
            base_availability_4k: RequestAvailability::Unknown,
            watch_item_id: None,
            trailer_url: None,
            seasons: vec![
                DemoSeason {
                    season_number: 1,
                    name: "Season 1".to_string(),
                    episode_count: 15,
                    air_date: Some("2025-01-09".to_string()),
                    overview: "Fifteen consecutive hours inside Pittsburgh Trauma Medical Center.".to_string(),
                    poster_file: "demo_pitt.jpg".to_string(),
                    base_availability: RequestAvailability::Unknown,
                    base_availability_4k: RequestAvailability::Unknown,
                },
                DemoSeason {
                    season_number: 2,
                    name: "Season 2".to_string(),
                    episode_count: 15,
                    air_date: Some("2026-01-08".to_string()),
                    overview: "A new holiday shift pushes the ER team to its limit.".to_string(),
                    poster_file: "demo_pitt.jpg".to_string(),
                    base_availability: RequestAvailability::Unknown,
                    base_availability_4k: RequestAvailability::Unknown,
                },
            ],
            cast: vec![cast(1640, "Noah Wyle", "Dr. Michael Robinavitch", "cast_wyle.jpg")],
            sections: vec![DiscoverSection::Trending, DiscoverSection::PopularTv],
        },
        DemoTitle {
            tmdb_id: 157239,
            media_type: RequestMediaKind::Tv,
            title: "Alien: Earth".to_string(),
            tagline: Some("We were safer in space.".to_string()),
            overview: "When a mysterious space vessel crash-lands on Earth, a young woman and a tactical squad make a fateful discovery that puts them face-to-face with the planet's greatest threat.".to_string(),
            release_date: Some("2025-08-12".to_string()),
            year: Some(2025),
            runtime_mins: Some(54),
            status_text: Some("Upcoming".to_string()),
            vote_average: Some(7.8),
            content_rating: Some("TV-MA".to_string()),
            genres: vec!["Sci-Fi & Fantasy".to_string(), "Horror".to_string()],
            poster_file: "demo_alien_earth.jpg".to_string(),
            backdrop_file: "demo_alien_earth_bd.jpg".to_string(),
            base_availability: RequestAvailability::Unknown,
            base_availability_4k: RequestAvailability::Unknown,
            watch_item_id: None,
            trailer_url: None,
            seasons: vec![DemoSeason {
                season_number: 1,
                name: "Season 1".to_string(),
                episode_count: 8,
                air_date: Some("2025-08-12".to_string()),
                overview: "First season set two years before the events of the original film.".to_string(),
                poster_file: "demo_alien_earth.jpg".to_string(),
                base_availability: RequestAvailability::Unknown,
                base_availability_4k: RequestAvailability::Unknown,
            }],
            cast: Vec::new(),
            sections: vec![DiscoverSection::Trending, DiscoverSection::UpcomingTv],
        },
    ];

    // Pre-seeded realistic requests across all statuses so both My Requests and Admin Queue
    // feel alive immediately on first load.
    let requests = vec![
        // Completed request (Dune: Part Two)
        DemoRequest {
            id: 101,
            media_type: RequestMediaKind::Movie,
            tmdb_id: 693134,
            status: MediaRequestStatus::Completed,
            is_4k: true,
            seasons: Vec::new(),
            seerr_user_id: 2,
            mchub_user_id: "demo-alex".to_string(),
            requested_by_name: "Alex Rivera".to_string(),
            created_at: ts(72),
            updated_at: Some(ts(60)),
        },
        // Declined request (Fantastic Four)
        DemoRequest {
            id: 102,
            media_type: RequestMediaKind::Movie,
            tmdb_id: 617126,
            status: MediaRequestStatus::Declined,
            is_4k: false,
            seasons: Vec::new(),
            seerr_user_id: 2,
            mchub_user_id: "demo-alex".to_string(),
            requested_by_name: "Alex Rivera".to_string(),
            created_at: ts(48),
            updated_at: Some(ts(40)),
        },
        // Approved & Processing movie (The Gorge)
        DemoRequest {
            id: 103,
            media_type: RequestMediaKind::Movie,
            tmdb_id: 950396,
            status: MediaRequestStatus::Approved,
            is_4k: false,
            seasons: Vec::new(),
            seerr_user_id: 2,
            mchub_user_id: "demo-alex".to_string(),
            requested_by_name: "Alex Rivera".to_string(),
            created_at: ts(26),
            updated_at: Some(ts(20)),
        },
        // Approved & Processing TV S2 (Andor)
        DemoRequest {
            id: 104,
            media_type: RequestMediaKind::Tv,
            tmdb_id: 83867,
            status: MediaRequestStatus::Approved,
            is_4k: false,
            seasons: vec![2],
            seerr_user_id: 3,
            mchub_user_id: "demo-sam".to_string(),
            requested_by_name: "Sam Chen".to_string(),
            created_at: ts(18),
            updated_at: Some(ts(15)),
        },
        // Failed dispatch (The Pitt S1) — exercises Admin Retry!
        DemoRequest {
            id: 105,
            media_type: RequestMediaKind::Tv,
            tmdb_id: 250307,
            status: MediaRequestStatus::Failed,
            is_4k: false,
            seasons: vec![1],
            seerr_user_id: 3,
            mchub_user_id: "demo-sam".to_string(),
            requested_by_name: "Sam Chen".to_string(),
            created_at: ts(12),
            updated_at: Some(ts(11)),
        },
        // Pending 4K movie upgrade (Interstellar 4K) — Sam
        DemoRequest {
            id: 106,
            media_type: RequestMediaKind::Movie,
            tmdb_id: 157336,
            status: MediaRequestStatus::Pending,
            is_4k: true,
            seasons: Vec::new(),
            seerr_user_id: 3,
            mchub_user_id: "demo-sam".to_string(),
            requested_by_name: "Sam Chen".to_string(),
            created_at: ts(8),
            updated_at: None,
        },
        // Pending 4K TV season (Severance S2 4K) — Sam
        DemoRequest {
            id: 107,
            media_type: RequestMediaKind::Tv,
            tmdb_id: 95396,
            status: MediaRequestStatus::Pending,
            is_4k: true,
            seasons: vec![2],
            seerr_user_id: 3,
            mchub_user_id: "demo-sam".to_string(),
            requested_by_name: "Sam Chen".to_string(),
            created_at: ts(6),
            updated_at: None,
        },
        // Pending TV season (Silo S2 Standard) — Alex (leaves S1 Available, S2 Pending, S3 Unrequested!)
        DemoRequest {
            id: 108,
            media_type: RequestMediaKind::Tv,
            tmdb_id: 125988,
            status: MediaRequestStatus::Pending,
            is_4k: false,
            seasons: vec![2],
            seerr_user_id: 2,
            mchub_user_id: "demo-alex".to_string(),
            requested_by_name: "Alex Rivera".to_string(),
            created_at: ts(4),
            updated_at: None,
        },
        // Pending movie (Mickey 17 Standard) — Alex
        DemoRequest {
            id: 109,
            media_type: RequestMediaKind::Movie,
            tmdb_id: 696506,
            status: MediaRequestStatus::Pending,
            is_4k: false,
            seasons: Vec::new(),
            seerr_user_id: 2,
            mchub_user_id: "demo-alex".to_string(),
            requested_by_name: "Alex Rivera".to_string(),
            created_at: ts(2),
            updated_at: None,
        },
    ];

    DemoInner {
        titles,
        requests,
        next_request_id: 110,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::SessionRecord;
    use mchub_models::UserSummary;

    fn fake_auth(id: &str, username: &str, display: &str, is_admin: bool) -> AuthUser {
        AuthUser {
            session: SessionRecord {
                token_hash: format!("hash-{id}"),
                user: UserSummary {
                    id: id.to_string(),
                    username: username.to_string(),
                    display_name: display.to_string(),
                    is_admin,
                    has_avatar: false,
                    avatar_url: None,
                },
                jf_token_enc: Vec::new(),
                jf_device_id: "demo-dev".to_string(),
                seerr_cookies_enc: Some(b"demo".to_vec()),
                seerr_username: Some(username.to_string()),
                seerr_email: None,
                seerr_last_error: None,
                expires_at: "2099-01-01T00:00:00Z".to_string(),
            },
            jf_access_token: "demo-token".to_string(),
            seerr_cookies: Some("mchub_demo_seerr=1".to_string()),
        }
    }

    #[test]
    fn demo_store_supports_movie_4k_tv_seasons_approval_and_cancel() {
        let store = DemoRequestsStore::new();
        let alex = fake_auth("demo-alex", "alex", "Alex Rivera", false);
        let admin = fake_auth("demo-admin", "admin", "Taylor (Admin)", true);

        // Silo starts with S1 Available, S2 Pending, S3 Unknown + playable watch_item_id.
        let silo = store
            .title_detail(RequestMediaKind::Tv, 125988, &alex)
            .expect("silo detail");
        assert_eq!(silo.watch_item_id.as_deref(), Some("demo-show-silo"));
        assert_eq!(silo.seasons[0].availability, RequestAvailability::Available);
        assert_eq!(silo.seasons[1].availability, RequestAvailability::Pending);
        assert_eq!(silo.seasons[2].availability, RequestAvailability::Unknown);

        // Alex requests Silo S3 in 4K -> Pending.
        let created = store
            .create_request(
                &alex,
                &CreateMediaRequestBody {
                    media_type: RequestMediaKind::Tv,
                    tmdb_id: 125988,
                    seasons: Some(RequestSeasonsSelection::Numbers(vec![3])),
                    is_4k: true,
                },
            )
            .expect("create tv 4k season request");
        assert_eq!(created.status, MediaRequestStatus::Pending);
        assert!(created.is_4k);
        assert_eq!(created.seasons, vec![3]);
        assert!(created.can_cancel);

        // Duplicate request for same season+tier fails with 409 seerr_already_requested.
        let dup_err = store
            .create_request(
                &alex,
                &CreateMediaRequestBody {
                    media_type: RequestMediaKind::Tv,
                    tmdb_id: 125988,
                    seasons: Some(RequestSeasonsSelection::Numbers(vec![3])),
                    is_4k: true,
                },
            )
            .unwrap_err();
        assert_eq!(dup_err.status_code(), StatusCode::CONFLICT);
        assert_eq!(dup_err.code(), "seerr_already_requested");

        // Non-admin cannot access queue or approve.
        assert_eq!(
            store
                .queue(&alex, RequestsFilter::Pending, 1)
                .unwrap_err()
                .status_code(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            store
                .approve_request(created.id, &alex)
                .unwrap_err()
                .status_code(),
            StatusCode::FORBIDDEN
        );

        // Admin approves -> Processing.
        let approved = store
            .approve_request(created.id, &admin)
            .expect("admin approve");
        assert_eq!(approved.status, MediaRequestStatus::Approved);

        // Alex cancels their own pending Mickey 17 request (109).
        store
            .delete_request(109, &alex)
            .expect("alex cancels own pending request");
        let mickey = store
            .title_detail(RequestMediaKind::Movie, 696506, &alex)
            .expect("mickey detail");
        assert_eq!(mickey.availability, RequestAvailability::Unknown);
    }

    #[test]
    fn demo_store_enforces_blocklist_and_member_quota() {
        let store = DemoRequestsStore::new();
        let alex = fake_auth("demo-alex", "alex", "Alex Rivera", false);

        // Blocklisted movie is rejected.
        let blocked = store
            .create_request(
                &alex,
                &CreateMediaRequestBody {
                    media_type: RequestMediaKind::Movie,
                    tmdb_id: 617126,
                    seasons: None,
                    is_4k: false,
                },
            )
            .unwrap_err();
        assert_eq!(blocked.status_code(), StatusCode::FORBIDDEN);

        // Alex starts with 3 non-declined movie requests (101, 103, 109); limit is 5.
        for tmdb_id in [1233413_u64, 1100988] {
            store
                .create_request(
                    &alex,
                    &CreateMediaRequestBody {
                        media_type: RequestMediaKind::Movie,
                        tmdb_id,
                        seasons: None,
                        is_4k: false,
                    },
                )
                .expect("within quota");
        }
        // 6th movie request hits 403 seerr_quota_exceeded.
        let over = store
            .create_request(
                &alex,
                &CreateMediaRequestBody {
                    media_type: RequestMediaKind::Movie,
                    tmdb_id: 687163,
                    seasons: None,
                    is_4k: false,
                },
            )
            .unwrap_err();
        assert_eq!(over.status_code(), StatusCode::FORBIDDEN);
        assert_eq!(over.code(), "seerr_quota_exceeded");
    }
}
