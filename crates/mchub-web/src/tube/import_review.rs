//! Pure logic for the subscription import review (`/youtube/import`): grouping, search, counts,
//! slot maths, labels, and the journal that keeps optimistic ticks alive across refetches.

use std::collections::{HashSet, VecDeque};

use mchub_models::{
    TubeImportKind, TubeImportReview, TubeImportReviewSelectionRequest, TubeImportReviewStatus,
    TubeImportSelection, TUBE_MAX_SUBSCRIPTIONS,
};

use crate::tube::subscriptions::{format_thousands, plural};

pub const SECTION_COUNT: usize = 5;
/// Page order of the groups.
pub const SECTION_ORDER: [TubeImportKind; SECTION_COUNT] = [
    TubeImportKind::Other,
    TubeImportKind::Unchecked,
    TubeImportKind::Artist,
    TubeImportKind::Topic,
    TubeImportKind::Unavailable,
];

pub fn section_index(kind: TubeImportKind) -> usize {
    match kind {
        TubeImportKind::Other => 0,
        TubeImportKind::Unchecked => 1,
        TubeImportKind::Artist => 2,
        TubeImportKind::Topic => 3,
        TubeImportKind::Unavailable => 4,
    }
}

pub fn section_title(kind: TubeImportKind, check_finished: bool) -> &'static str {
    match kind {
        TubeImportKind::Other => "Channels",
        TubeImportKind::Unchecked if check_finished => "Couldn't be checked",
        TubeImportKind::Unchecked => "Not checked yet",
        TubeImportKind::Artist => "Official artists",
        TubeImportKind::Topic => "YouTube Music auto-generated",
        TubeImportKind::Unavailable => "No longer on YouTube",
    }
}

pub fn section_description(kind: TubeImportKind, check_finished: bool) -> &'static str {
    match kind {
        TubeImportKind::Other => "Creators and other channels.",
        TubeImportKind::Unchecked if check_finished => {
            "McHub couldn't tell whether these are artist channels."
        }
        TubeImportKind::Unchecked => "Waiting to be checked for official artist channels.",
        TubeImportKind::Artist => "Channels YouTube marks as official artists.",
        TubeImportKind::Topic => "Topic channels that YouTube Music creates for artists.",
        TubeImportKind::Unavailable => "These can't be imported.",
    }
}

pub fn check_finished(status: &TubeImportReviewStatus) -> bool {
    status.checked >= status.to_check
}

// ---------------------------------------------------------------------------
// Search, grouping and counts
// ---------------------------------------------------------------------------

pub fn normalize_query(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// Lowercased name and handle per item, so typing never re-lowercases the whole list.
pub fn search_keys(review: &TubeImportReview) -> Vec<String> {
    review
        .items
        .iter()
        .map(|item| {
            // The newline keeps a query from matching across the two fields.
            format!(
                "{}\n{}",
                item.name.to_lowercase(),
                item.handle.as_deref().unwrap_or_default().to_lowercase()
            )
        })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SectionSummary {
    /// Channels in the group, ignoring the search.
    pub total: usize,
    pub selected: usize,
    /// Item indices that match the search (all of them without one), in file order.
    pub matching: Vec<usize>,
    pub matching_selected: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewSummary {
    pub sections: [SectionSummary; SECTION_COUNT],
    pub selected_ids: HashSet<String>,
}

/// One pass over the items. `query` must already be [`normalize_query`]d.
pub fn summarize(review: &TubeImportReview, keys: &[String], query: &str) -> ReviewSummary {
    let mut summary = ReviewSummary::default();
    for (idx, item) in review.items.iter().enumerate() {
        let selected = item.is_selected(&review.defaults);
        let matches = query.is_empty() || keys.get(idx).is_some_and(|k| k.contains(query));
        let section = &mut summary.sections[section_index(item.kind)];
        section.total += 1;
        if selected {
            section.selected += 1;
            summary.selected_ids.insert(item.channel_id.clone());
        }
        if matches {
            section.matching.push(idx);
            section.matching_selected += usize::from(selected);
        }
    }
    summary
}

/// The ticked channels, in file order: exactly what Import sends.
pub fn selected_channel_ids(review: &TubeImportReview) -> Vec<String> {
    review
        .items
        .iter()
        .filter(|item| item.is_selected(&review.defaults))
        .map(|item| item.channel_id.clone())
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriState {
    None,
    Some,
    All,
}

impl TriState {
    pub fn of(selected: usize, total: usize) -> Self {
        if selected == 0 {
            Self::None
        } else if selected >= total {
            Self::All
        } else {
            Self::Some
        }
    }
}

/// What ticking or unticking a group's checkbox sends. While searching it only touches the
/// matching channels.
pub fn group_toggle(
    review: &TubeImportReview,
    summary: &ReviewSummary,
    kind: TubeImportKind,
    searching: bool,
) -> Option<TubeImportSelection> {
    let section = &summary.sections[section_index(kind)];
    let (selected, total) = if searching {
        (section.matching_selected, section.matching.len())
    } else {
        (section.selected, section.total)
    };
    if kind == TubeImportKind::Unavailable || total == 0 {
        return None;
    }
    let selected = TriState::of(selected, total) != TriState::All;
    Some(if searching {
        TubeImportSelection::Channels {
            channel_ids: section
                .matching
                .iter()
                .filter_map(|&idx| review.items.get(idx))
                .map(|item| item.channel_id.clone())
                .collect(),
            selected,
        }
    } else {
        TubeImportSelection::Group { kind, selected }
    })
}

// ---------------------------------------------------------------------------
// Optimistic changes
// ---------------------------------------------------------------------------

/// Applies a selection the way the server does.
pub fn apply_selection(review: &mut TubeImportReview, selection: &TubeImportSelection) {
    match selection {
        TubeImportSelection::Group { kind, selected } => {
            if review.defaults.set(*kind, *selected) {
                for item in review.items.iter_mut().filter(|i| i.kind == *kind) {
                    item.selected = None;
                }
            }
        }
        TubeImportSelection::Channels {
            channel_ids,
            selected,
        } => {
            let ids: HashSet<&str> = channel_ids.iter().map(String::as_str).collect();
            for item in review.items.iter_mut().filter(|i| {
                i.kind != TubeImportKind::Unavailable && ids.contains(i.channel_id.as_str())
            }) {
                item.selected = Some(*selected);
            }
        }
    }
}

/// Selection requests in the order they were made. A change stays here until a fetch that
/// started after the server acknowledged it has arrived, and is replayed onto every older copy.
#[derive(Debug, Default)]
pub struct SelectionJournal {
    entries: VecDeque<TubeImportReviewSelectionRequest>,
    /// Leading entries the server has acknowledged.
    acked: usize,
    /// Entries ever removed from the front.
    retired: u64,
    /// Bumped by [`Self::clear`], so a reply to a dropped request can be ignored.
    epoch: u64,
}

impl SelectionJournal {
    pub fn push(&mut self, request: TubeImportReviewSelectionRequest) {
        self.entries.push_back(request);
    }

    pub fn next_unsent(&self) -> Option<&TubeImportReviewSelectionRequest> {
        self.entries.get(self.acked)
    }

    pub fn acknowledge(&mut self) {
        self.acked = (self.acked + 1).min(self.entries.len());
    }

    /// Drops the request that was being sent; later ones still go.
    pub fn reject(&mut self) {
        self.entries.remove(self.acked);
    }

    pub fn clear(&mut self) {
        self.retired += self.entries.len() as u64;
        self.entries.clear();
        self.acked = 0;
        self.epoch += 1;
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Take before starting a fetch and hand to [`Self::reconcile`] with its result.
    pub fn mark(&self) -> u64 {
        self.retired + self.acked as u64
    }

    /// Forgets what the fetched copy already contains and replays the rest onto it.
    pub fn reconcile(&mut self, fetched: &mut TubeImportReview, mark: u64) {
        while self.retired < mark && self.acked > 0 {
            self.entries.pop_front();
            self.acked -= 1;
            self.retired += 1;
        }
        for request in &self.entries {
            if request.review_id == fetched.review_id {
                apply_selection(fetched, &request.selection);
            }
        }
    }
}

/// Removes what a commit just imported, ahead of the refetch.
pub fn apply_commit(review: &mut TubeImportReview, imported: &[String], subscribed_total: usize) {
    let imported: HashSet<&str> = imported.iter().map(String::as_str).collect();
    review
        .items
        .retain(|item| !imported.contains(item.channel_id.as_str()));
    review.subscribed_total = subscribed_total;
}

// ---------------------------------------------------------------------------
// Slots and labels
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slots {
    pub selected: usize,
    pub limit: usize,
    /// Free subscription slots before this import.
    pub left: usize,
    /// How many to untick before the selection fits.
    pub over: usize,
}

impl Slots {
    pub fn new(selected: usize, subscribed_total: usize, limit: usize) -> Self {
        let limit = if limit == 0 {
            TUBE_MAX_SUBSCRIPTIONS
        } else {
            limit
        };
        let left = limit.saturating_sub(subscribed_total);
        Self {
            selected,
            limit,
            left,
            over: selected.saturating_sub(left),
        }
    }

    pub fn can_import(self) -> bool {
        self.selected > 0 && self.over == 0
    }

    pub fn summary(self) -> String {
        format!(
            "{} selected · {} {} left",
            format_thousands(self.selected),
            format_thousands(self.left),
            plural(self.left, "slot", "slots")
        )
    }

    pub fn warning(self) -> Option<String> {
        (self.over > 0).then(|| {
            format!(
                "Untick {} {} to fit the limit of {} subscriptions.",
                format_thousands(self.over),
                plural(self.over, "channel", "channels"),
                format_thousands(self.limit)
            )
        })
    }

    pub fn button_label(self) -> String {
        format!("Import {}", channels(self.selected))
    }
}

fn channels(n: usize) -> String {
    format!(
        "{} {}",
        format_thousands(n),
        plural(n, "channel", "channels")
    )
}

pub fn header_line(listed: usize, already_subscribed: usize) -> String {
    let mut line = format!("{} to review", channels(listed));
    if already_subscribed > 0 {
        line.push_str(&format!(
            " · {} already in your subscriptions",
            format_thousands(already_subscribed)
        ));
    }
    line
}

pub fn progress_line(status: &TubeImportReviewStatus) -> String {
    format!(
        "Checked {} of {}",
        format_thousands(status.checked),
        channels(status.to_check)
    )
}

/// What screen readers hear. It only changes every ten percent, so ticks aren't read out.
pub fn progress_announcement(status: &TubeImportReviewStatus) -> String {
    if check_finished(status) {
        String::new()
    } else if status.check_paused {
        "Artist check paused. YouTube is limiting requests.".to_string()
    } else {
        format!(
            "Checking artist channels, {} percent done.",
            status.checked * 100 / status.to_check / 10 * 10
        )
    }
}

/// The "review in progress" line shown away from the review page.
pub fn pending_line(status: &TubeImportReviewStatus) -> String {
    let mut line = format!(
        "Import in progress: {} to review",
        channels(status.channels)
    );
    if !check_finished(status) {
        line.push_str(&format!(
            ", {} of {} checked",
            format_thousands(status.checked),
            format_thousands(status.to_check)
        ));
    }
    line.push('.');
    line
}

pub fn imported_message(imported: usize, still_checking: usize) -> String {
    let mut message = format!("Imported {}", channels(imported));
    if still_checking > 0 {
        message.push_str(&format!(
            ". {} {} still being checked.",
            format_thousands(still_checking),
            plural(still_checking, "is", "are")
        ));
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{TubeImportGroupDefaults, TubeImportReviewItem};

    fn item(id: &str, name: &str, kind: TubeImportKind) -> TubeImportReviewItem {
        TubeImportReviewItem {
            channel_id: id.to_string(),
            name: name.to_string(),
            handle: None,
            kind,
            selected: None,
        }
    }

    fn review() -> TubeImportReview {
        let mut alpha = item("a", "Alpha Workshop", TubeImportKind::Other);
        alpha.handle = Some("@MakerAlpha".to_string());
        TubeImportReview {
            review_id: "r1".to_string(),
            items: vec![
                alpha,
                item("b", "Bravo", TubeImportKind::Other),
                item("c", "Charlie - Topic", TubeImportKind::Topic),
                item("d", "Delta", TubeImportKind::Artist),
                item("e", "Echo", TubeImportKind::Unchecked),
                item("f", "Foxtrot", TubeImportKind::Unavailable),
            ],
            defaults: TubeImportGroupDefaults::default(),
            ..Default::default()
        }
    }

    fn summary_for(review: &TubeImportReview, query: &str) -> ReviewSummary {
        summarize(review, &search_keys(review), &normalize_query(query))
    }

    fn request(
        review_id: &str,
        selection: TubeImportSelection,
    ) -> TubeImportReviewSelectionRequest {
        TubeImportReviewSelectionRequest {
            review_id: review_id.to_string(),
            selection,
        }
    }

    fn channels_selection(ids: &[&str], selected: bool) -> TubeImportSelection {
        TubeImportSelection::Channels {
            channel_ids: ids.iter().map(|s| s.to_string()).collect(),
            selected,
        }
    }

    #[test]
    fn sections_cover_every_kind_in_page_order() {
        for (i, kind) in SECTION_ORDER.iter().enumerate() {
            assert_eq!(section_index(*kind), i);
        }
        assert_eq!(
            section_title(TubeImportKind::Unchecked, false),
            "Not checked yet"
        );
        assert_eq!(
            section_title(TubeImportKind::Unchecked, true),
            "Couldn't be checked"
        );
    }

    #[test]
    fn groups_and_counts_follow_the_defaults_and_overrides() {
        let mut r = review();
        let s = summary_for(&r, "");
        let counts: Vec<(usize, usize)> =
            s.sections.iter().map(|s| (s.total, s.selected)).collect();
        assert_eq!(counts, [(2, 2), (1, 0), (1, 0), (1, 0), (1, 0)]);
        assert_eq!(selected_channel_ids(&r), ["a", "b"]);

        r.items[1].selected = Some(false);
        r.items[3].selected = Some(true);
        r.items[5].selected = Some(true); // unavailable is never importable
        assert_eq!(selected_channel_ids(&r), ["a", "d"]);
        assert_eq!(summary_for(&r, "").selected_ids.len(), 2);
    }

    #[test]
    fn search_matches_name_or_handle_and_keeps_group_counts() {
        let r = review();
        for query in ["  workshop ", "@makeralpha", "makeral"] {
            let s = summary_for(&r, query);
            assert_eq!(s.sections[0].matching, [0], "{query}");
            assert_eq!(s.sections[0].total, 2);
            assert_eq!(s.sections[0].matching_selected, 1);
            assert!(s.sections[3].matching.is_empty());
        }
        assert!(summary_for(&r, "workshop@maker").sections[0]
            .matching
            .is_empty());
    }

    #[test]
    fn tri_state() {
        assert_eq!(TriState::of(0, 0), TriState::None);
        assert_eq!(TriState::of(0, 3), TriState::None);
        assert_eq!(TriState::of(2, 3), TriState::Some);
        assert_eq!(TriState::of(3, 3), TriState::All);
    }

    #[test]
    fn group_checkbox_acts_on_the_group_or_on_the_matches() {
        let mut r = review();
        let kind = TubeImportKind::Other;
        assert_eq!(
            group_toggle(&r, &summary_for(&r, ""), kind, false),
            Some(TubeImportSelection::Group {
                kind,
                selected: false
            })
        );
        r.items[1].selected = Some(false);
        // A partly ticked group ticks everything.
        assert_eq!(
            group_toggle(&r, &summary_for(&r, ""), kind, false),
            Some(TubeImportSelection::Group {
                kind,
                selected: true
            })
        );
        assert_eq!(
            group_toggle(&r, &summary_for(&r, "bravo"), kind, true),
            Some(channels_selection(&["b"], true))
        );
        assert_eq!(group_toggle(&r, &summary_for(&r, "zzz"), kind, true), None);
        assert_eq!(
            group_toggle(&r, &summary_for(&r, ""), TubeImportKind::Unavailable, false),
            None
        );
    }

    #[test]
    fn selections_apply_like_the_server() {
        let mut r = review();
        apply_selection(&mut r, &channels_selection(&["a", "c", "f"], false));
        assert_eq!(r.items[0].selected, Some(false));
        assert_eq!(r.items[5].selected, None);
        apply_selection(
            &mut r,
            &TubeImportSelection::Group {
                kind: TubeImportKind::Other,
                selected: true,
            },
        );
        assert_eq!(r.items[0].selected, None);
        assert_eq!(r.items[2].selected, Some(false));
        assert_eq!(selected_channel_ids(&r), ["a", "b"]);
    }

    #[test]
    fn journal_keeps_unconfirmed_ticks_over_older_fetches() {
        let mut journal = SelectionJournal::default();
        journal.push(request("r1", channels_selection(&["a"], false)));
        journal.push(request("r1", channels_selection(&["d"], true)));

        let before_ack = journal.mark();
        journal.acknowledge();
        assert_eq!(
            journal.next_unsent().map(|r| &r.selection),
            Some(&channels_selection(&["d"], true))
        );
        // Fetch started before the first ack: both are replayed.
        let mut stale = review();
        journal.reconcile(&mut stale, before_ack);
        assert_eq!(selected_channel_ids(&stale), ["b", "d"]);

        // Fetch started after it: the server has the first, so it is forgotten.
        let mut fresh = review();
        let mark = journal.mark();
        journal.reconcile(&mut fresh, mark);
        assert_eq!(selected_channel_ids(&fresh), ["a", "b", "d"]);
    }

    #[test]
    fn journal_drops_rejected_and_replaced_changes() {
        let mut journal = SelectionJournal::default();
        journal.push(request("r1", channels_selection(&["a"], false)));
        journal.push(request("r1", channels_selection(&["b"], false)));
        journal.reject();
        let mut r = review();
        let mark = journal.mark();
        journal.reconcile(&mut r, mark);
        assert_eq!(selected_channel_ids(&r), ["a"]);

        let mut other = review();
        other.review_id = "r2".to_string();
        journal.reconcile(&mut other, mark);
        assert_eq!(selected_channel_ids(&other), ["a", "b"]);

        let epoch = journal.epoch();
        journal.clear();
        assert_ne!(journal.epoch(), epoch);
        assert!(journal.next_unsent().is_none());
        // A mark taken before the clear must not retire changes made after it.
        journal.push(request("r1", channels_selection(&["a"], false)));
        journal.acknowledge();
        let mut late = review();
        journal.reconcile(&mut late, mark);
        assert_eq!(selected_channel_ids(&late), ["b"]);
    }

    #[test]
    fn commit_removes_imported_channels() {
        let mut r = review();
        apply_commit(&mut r, &["a".to_string(), "b".to_string()], 7);
        assert_eq!(r.items.len(), 4);
        assert_eq!(r.subscribed_total, 7);
    }

    #[test]
    fn slot_maths() {
        let fits = Slots::new(312, 20, 2_000);
        assert_eq!((fits.left, fits.over), (1_980, 0));
        assert!(fits.can_import());
        assert_eq!(fits.summary(), "312 selected · 1,980 slots left");
        assert_eq!(fits.button_label(), "Import 312 channels");
        assert_eq!(fits.warning(), None);

        let over = Slots::new(22, 1_980, 2_000);
        assert!(!over.can_import());
        assert_eq!(
            over.warning().as_deref(),
            Some("Untick 2 channels to fit the limit of 2,000 subscriptions.")
        );

        let full = Slots::new(1, 2_100, 0);
        assert_eq!((full.limit, full.left, full.over), (2_000, 0, 1));
        assert_eq!(full.button_label(), "Import 1 channel");
        assert!(!Slots::new(0, 0, 2_000).can_import());
    }

    #[test]
    fn labels() {
        assert_eq!(
            header_line(1_240, 312),
            "1,240 channels to review · 312 already in your subscriptions"
        );
        assert_eq!(header_line(1, 0), "1 channel to review");
        let mut status = TubeImportReviewStatus {
            active: true,
            channels: 1_240,
            to_check: 2_684,
            checked: 340,
            check_paused: false,
        };
        assert_eq!(progress_line(&status), "Checked 340 of 2,684 channels");
        assert_eq!(
            progress_announcement(&status),
            "Checking artist channels, 10 percent done."
        );
        assert_eq!(
            pending_line(&status),
            "Import in progress: 1,240 channels to review, 340 of 2,684 checked."
        );
        status.check_paused = true;
        assert!(progress_announcement(&status).contains("paused"));
        status.checked = 2_684;
        assert_eq!(progress_announcement(&status), "");
        assert_eq!(
            pending_line(&status),
            "Import in progress: 1,240 channels to review."
        );
        assert_eq!(imported_message(312, 0), "Imported 312 channels");
        assert_eq!(
            imported_message(1, 1),
            "Imported 1 channel. 1 is still being checked."
        );
    }
}
