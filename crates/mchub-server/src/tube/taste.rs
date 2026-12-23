//! What one person is likely to enjoy: the ranking maths behind "For you" and autoplay.
//!
//! Pure functions; no I/O and nothing about anyone else. Two kinds of input meet here:
//!
//! - **What McHub knows about this person**: finished, left early, liked, "Not interested",
//!   passed over, channels followed.
//! - **What YouTube knows about the videos** ([`YouTubeFacts`], [`VideoFacts`]): which videos
//!   and channels it relates to each other and in what order, tags, views, dates, lengths.
//!
//! How much each input counts is learned per person:
//!
//! 1. Events (finished, left early, liked, "Not interested", shown but ignored) are replayed
//!    in time order. Each becomes a training row whose features only use what was known when
//!    the person decided, and updates the running [`State`] once its outcome is known. Videos
//!    that were on screen together ([`Slate`]) are all described at the same moment, so no
//!    input can give away which one was picked.
//! 2. A small logistic regression starts at fixed [`STANDARD_WEIGHTS`] and is pulled towards
//!    this person's choices, so little evidence means little change.
//! 3. The person's own weights are used only when they predict choices they were not trained
//!    on better than the standard ones ([`Report::own_weights`]). Autoplay has a second gate
//!    against YouTube's own order ([`Report::up_next`]). Picks are only compared within one
//!    slate: what someone passed over says nothing next to what they found by searching.
//!
//! Nothing here is stored: everything is recomputed from the event log, so deleting history or
//! resetting forgets it completely.

use mchub_models::{TubeForYouReason, TubeVideoKind};
use std::collections::{HashMap, HashSet};

/// Number of model inputs, including the constant.
const N: usize = 16;
type Row = [f64; N];

const BIAS: usize = 0;
const CHANNEL: usize = 1;
const NEW_CHANNEL: usize = 2;
const SUBSCRIBED: usize = 3;
const SIMILAR: usize = 4;
const SIMILAR_TO_DISLIKED: usize = 5;
const WORDS: usize = 6;
const LENGTH: usize = 7;
const SHORT: usize = 8;
const LIVE: usize = 9;
const FRESH: usize = 10;
const VIEWS: usize = 11;
const SIMILAR_CHANNEL: usize = 12;
const STANDOUT: usize = 13;
const YOUTUBE: usize = 14;
const OFFERED: usize = 15;

/// Where everyone starts. Order matches the constants above.
const STANDARD_WEIGHTS: Row = [
    -0.3, // constant
    2.0,  // how this channel's videos went before
    -0.2, // never watched this channel
    0.7,  // subscribed
    2.2,  // related to videos they enjoyed
    -1.5, // related to videos they rejected or left
    1.2,  // title words from videos they enjoyed
    0.5,  // lengths they tend to finish
    -0.3, // Short
    -0.3, // live
    0.5,  // recently published
    0.15, // widely viewed
    0.8,  // YouTube relates its channel to videos they enjoyed (or rejected)
    0.4,  // doing better than usual for its channel
    1.0,  // YouTube's own place for it next to the current video
    0.0,  // it was one of several on screen; absorbs that most of those are passed over
];

/// How firmly each weight is held at its standard value (1 / variance).
const PRIOR_PRECISION: f64 = 1.5;
const BIAS_PRECISION: f64 = 0.5;

const DAY: f64 = 86_400.0;
/// Evidence loses half its strength over this many days, so taste can change.
const HALF_LIFE_DAYS: f64 = 60.0;
/// "Related to what you watched" should follow current interests more closely.
const SIMILAR_HALF_LIFE_DAYS: f64 = 21.0;

/// Fewest examples before a person's own weights are considered.
const MIN_EXAMPLES: usize = 40;
/// Fewest liked and disliked examples each in a held-out comparison.
const MIN_PER_SIDE: usize = 8;
/// A challenger must separate liked from disliked at least this well (0.5 is a coin toss).
const MIN_AUC: f64 = 0.6;
/// Fewest slates with both a good pick and something passed over in such a comparison.
const MIN_SLATES: usize = 12;
/// How many standard errors a challenger must win by (one-sided 95%), so luck rarely passes.
const WIN_ERRORS: f64 = 1.645;
/// Decisions this close together belong to one sitting.
const SITTING_SECS: i64 = 30 * 60;
/// A sitting is described as it was at its start, so it cannot go on for ever.
const LONGEST_SITTING_SECS: i64 = 2 * 3_600;

const CHANNEL_WINDOW: usize = 12;
const MAX_PER_CHANNEL: usize = 2;
const MAX_PER_SOURCE: usize = 3;
/// Every this many places, one goes to a channel the person has never watched.
const EXPLORE_EVERY: usize = 6;
/// Each time a video was shown and passed over, its score is multiplied by this.
const PASSED_OVER_FACTOR: f64 = 0.85;

/// What the ranking knows about a video.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoFacts {
    pub video_id: String,
    pub channel_id: String,
    pub title: String,
    pub kind: TubeVideoKind,
    pub duration_secs: Option<u64>,
    pub views: Option<u64>,
    /// What this channel's videos typically get.
    pub usual_views: Option<u64>,
    pub published_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    /// They played it; `enjoyed` says how that went.
    Watched,
    /// They liked, saved or opened it, but how much they watched is unknown.
    Picked,
    /// They marked it "Not interested".
    Rejected,
    /// It was on screen and they passed it over.
    PassedOver,
    /// Imported history: says what they like, but not what they chose it over.
    Imported,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub facts: VideoFacts,
    /// When they opened, rejected or passed over the video. Unix seconds, like all times here.
    pub chosen_at: i64,
    /// When the outcome was known.
    pub at: i64,
    /// `0.0` (disliked) to `1.0` (enjoyed).
    pub enjoyed: f64,
    pub weight: f64,
    pub kind: EventKind,
    /// McHub had just shown it as a suggestion, among others.
    pub suggested: bool,
}

/// What YouTube says about the videos a person has dealt with, by video id.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct YouTubeFacts {
    /// Related videos, in YouTube's order.
    pub related: HashMap<String, Vec<String>>,
    /// Channels of the videos in `related`, where known.
    pub channels: HashMap<String, String>,
    /// Tags set by the uploader. Known only for videos someone here opened.
    pub tags: HashMap<String, Vec<String>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Report {
    /// Choices learned from (videos merely passed over are not counted).
    pub examples: usize,
    /// The person's own weights beat the standard ones on held-out choices.
    pub own_weights: bool,
    /// Our order beat YouTube's own order on held-out choices.
    pub up_next: bool,
}

// ---------------------------------------------------------------------------------------------
// Running evidence
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
struct Evidence {
    good: f64,
    bad: f64,
}

impl Evidence {
    fn add(&mut self, enjoyed: f64, strength: f64) {
        let lean = (enjoyed - 0.5) * 2.0;
        if lean >= 0.0 {
            self.good += lean * strength;
        } else {
            self.bad -= lean * strength;
        }
    }

    /// `-1..1`, pulled towards 0 while there is little evidence.
    fn lean(&self, scale: f64, doubt: f64) -> f64 {
        let (good, bad) = (self.good * scale, self.bad * scale);
        (good - bad) / (good + bad + doubt)
    }
}

/// Decayed sum of related-list contributions for one video, plus its strongest source.
#[derive(Clone, Debug, Default)]
struct Similar {
    total: f64,
    best: f64,
    source: usize,
}

#[derive(Debug, Default)]
struct State {
    /// Decay reference: all sums are stored as if measured at this time.
    now: i64,
    channels: HashMap<String, Evidence>,
    words: HashMap<String, Evidence>,
    lengths: [Evidence; 5],
    similar: HashMap<String, Similar>,
    similar_to_disliked: HashMap<String, f64>,
    /// Channels YouTube relates to videos this person liked or rejected.
    similar_channels: HashMap<String, Evidence>,
    /// Titles of the videos behind `similar`.
    sources: Vec<String>,
}

fn decay(age_secs: i64, half_life_days: f64) -> f64 {
    (-(age_secs as f64) / (half_life_days * DAY)).exp2()
}

/// Earlier places in a related list are stronger hints.
fn rank_weight(rank: usize) -> f64 {
    1.0 / ((rank + 2) as f64).log2()
}

fn length_bucket(duration_secs: Option<u64>) -> usize {
    match duration_secs {
        None | Some(0) => 0,
        Some(d) if d < 4 * 60 => 1,
        Some(d) if d < 20 * 60 => 2,
        Some(d) if d < 60 * 60 => 3,
        Some(_) => 4,
    }
}

const COMMON_WORDS: [&str; 40] = [
    "the", "and", "for", "you", "your", "with", "this", "that", "from", "are", "was", "how", "why",
    "what", "when", "who", "all", "our", "out", "not", "but", "can", "has", "have", "will", "its",
    "into", "about", "more", "most", "just", "new", "now", "get", "got", "official", "video",
    "full", "episode", "part",
];

const MAX_WORDS: usize = 12;

fn topic_words<'a>(texts: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let parts = texts
        .into_iter()
        .flat_map(|text| text.split(|c: char| !c.is_alphanumeric()));
    for raw in parts {
        let word = raw.to_lowercase();
        if word.chars().count() < 3
            || word.chars().all(|c| c.is_numeric())
            || COMMON_WORDS.contains(&word.as_str())
            || words.contains(&word)
        {
            continue;
        }
        words.push(word);
        if words.len() == MAX_WORDS {
            break;
        }
    }
    words
}

fn flag(on: bool) -> f64 {
    f64::from(u8::from(on))
}

fn log_views(views: u64) -> f64 {
    (views as f64 + 1.0).log10()
}

/// Squashes a non-negative sum into `0..1`.
fn squash(x: f64) -> f64 {
    x / (1.0 + x)
}

impl State {
    /// Takes in one event and what YouTube says about its video.
    fn learn(&mut self, event: &Event, youtube: &YouTubeFacts) {
        // Passing something over is a hint, a rejection is a statement.
        let strength = event.weight * decay(self.now - event.at, HALF_LIFE_DAYS);
        let facts = &event.facts;
        if !facts.channel_id.is_empty() {
            self.channels
                .entry(facts.channel_id.clone())
                .or_default()
                .add(event.enjoyed, strength);
        }
        let words = topic_words([facts.title.as_str()]);
        // Tags name the topic when the title does not, but are also stuffed with guesses.
        let tags = youtube.tags.get(&facts.video_id).into_iter().flatten();
        let mut tag_words = topic_words(tags.map(String::as_str));
        tag_words.retain(|w| !words.contains(w));
        let weighted = words.into_iter().map(|w| (w, strength));
        for (word, strength) in weighted.chain(tag_words.into_iter().map(|w| (w, strength / 2.0))) {
            self.words
                .entry(word)
                .or_default()
                .add(event.enjoyed, strength);
        }
        self.lengths[length_bucket(facts.duration_secs)].add(event.enjoyed, strength);

        if event.kind == EventKind::PassedOver {
            return;
        }
        let Some(list) = youtube.related.get(&facts.video_id) else {
            return;
        };
        let lean = (event.enjoyed - 0.5) * 2.0;
        let strength =
            lean.abs() * event.weight.min(2.0) * decay(self.now - event.at, SIMILAR_HALF_LIFE_DAYS);
        if strength <= 0.0 {
            return;
        }
        for (rank, id) in list.iter().enumerate() {
            if let Some(channel) = youtube.channels.get(id) {
                if *channel != facts.channel_id {
                    let entry = self.similar_channels.entry(channel.clone()).or_default();
                    entry.add(flag(lean > 0.0), strength * rank_weight(rank));
                }
            }
        }
        if lean > 0.0 {
            let source = self.sources.len();
            self.sources.push(facts.title.clone());
            for (rank, id) in list.iter().enumerate() {
                let part = strength * rank_weight(rank);
                let entry = self.similar.entry(id.clone()).or_default();
                entry.total += part;
                if part > entry.best {
                    entry.best = part;
                    entry.source = source;
                }
            }
        } else {
            for (rank, id) in list.iter().enumerate() {
                *self.similar_to_disliked.entry(id.clone()).or_default() +=
                    strength * rank_weight(rank);
            }
        }
    }

    /// Model inputs for `facts` as seen at time `at`. [`YOUTUBE`] stays 0: only a video
    /// offered next to another has a place in YouTube's order.
    fn features(&self, facts: &VideoFacts, subscribed: bool, at: i64) -> Row {
        // Sums are stored relative to `self.now`; undo the decay between `at` and then.
        let back = |half_life: f64| decay(at - self.now, half_life);
        let scale = back(HALF_LIFE_DAYS);
        let similar_scale = back(SIMILAR_HALF_LIFE_DAYS);
        let channel = self.channels.get(&facts.channel_id);
        let words = topic_words([facts.title.as_str()]);
        let word_lean = if words.is_empty() {
            0.0
        } else {
            let sum: f64 = words
                .iter()
                .filter_map(|w| self.words.get(w))
                .map(|e| e.lean(scale, 3.0))
                .sum();
            (2.0 * sum / words.len() as f64).clamp(-1.0, 1.0)
        };
        let similar = self
            .similar
            .get(&facts.video_id)
            .map_or(0.0, |s| squash(s.total * similar_scale));
        let disliked = self
            .similar_to_disliked
            .get(&facts.video_id)
            .map_or(0.0, |s| squash(s * similar_scale));
        let age_days = facts
            .published_at
            .filter(|p| *p > 0)
            .map(|p| at.saturating_sub(p).max(0) as f64 / DAY);
        let fresh = age_days.map_or(0.0, |days| (-days / 7.0).exp());
        let views = facts
            .views
            .map_or(0.0, |v| ((log_views(v) - 4.0) / 3.0).clamp(-1.0, 1.0));
        let standout = match (facts.views, facts.usual_views) {
            (Some(views), Some(usual)) => {
                let gap = (log_views(views) - log_views(usual)).clamp(-1.0, 1.0);
                // A new upload has not had time to collect its views.
                if age_days.is_some_and(|days| days < 7.0) {
                    gap.max(0.0)
                } else {
                    gap
                }
            }
            _ => 0.0,
        };
        let similar_channel = self
            .similar_channels
            .get(&facts.channel_id)
            .map_or(0.0, |e| e.lean(similar_scale, 1.0));
        let mut row = [0.0; N];
        row[BIAS] = 1.0;
        row[CHANNEL] = channel.map_or(0.0, |e| e.lean(scale, 1.5));
        row[NEW_CHANNEL] = flag(channel.is_none() && !subscribed);
        row[SUBSCRIBED] = flag(subscribed);
        row[SIMILAR] = similar;
        row[SIMILAR_TO_DISLIKED] = disliked;
        row[WORDS] = word_lean;
        row[LENGTH] = self.lengths[length_bucket(facts.duration_secs)].lean(scale, 3.0);
        row[SHORT] = flag(facts.kind == TubeVideoKind::Short);
        row[LIVE] = flag(facts.kind == TubeVideoKind::Live);
        row[FRESH] = fresh;
        row[VIEWS] = views;
        row[SIMILAR_CHANNEL] = similar_channel;
        row[STANDOUT] = standout;
        row
    }
}

// ---------------------------------------------------------------------------------------------
// Logistic regression held near a starting point
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Example {
    row: Row,
    enjoyed: f64,
    weight: f64,
    kind: EventKind,
    slate: Option<usize>,
    /// The slate was YouTube's related list next to a video.
    beside: bool,
}

impl Example {
    fn good(&self) -> bool {
        self.enjoyed >= 0.5
    }

    /// Inputs as the page would see them: no current video, nothing about how it was offered.
    fn page_row(&self) -> Row {
        let mut row = self.row;
        row[YOUTUBE] = 0.0;
        row[OFFERED] = 0.0;
        row
    }
}

/// `row` for a video YouTube put at `rank` next to the current one. Third place counts as 0,
/// like a video that was not offered at all, so the weight reflects the order alone.
/// [`STANDOUT`] is left out: looking up channel averages would hold up playback.
fn beside_current(mut row: Row, rank: usize) -> Row {
    row[YOUTUBE] = rank_weight(rank) - rank_weight(2);
    row[STANDOUT] = 0.0;
    row
}

fn dot(a: &Row, b: &Row) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn sigmoid(z: f64) -> f64 {
    1.0 / (1.0 + (-z).exp())
}

fn precision(i: usize) -> f64 {
    if i == BIAS || i == OFFERED {
        BIAS_PRECISION
    } else {
        PRIOR_PRECISION
    }
}

/// Lower-triangular Cholesky factor of a symmetric positive definite matrix.
fn cholesky(m: &[Row; N]) -> Option<[Row; N]> {
    let mut l = [[0.0; N]; N];
    for i in 0..N {
        for j in 0..=i {
            let sum: f64 = (0..j).map(|k| l[i][k] * l[j][k]).sum();
            if i == j {
                let d = m[i][i] - sum;
                if !(d.is_finite() && d > 0.0) {
                    return None;
                }
                l[i][i] = d.sqrt();
            } else {
                l[i][j] = (m[i][j] - sum) / l[j][j];
            }
        }
    }
    Some(l)
}

/// Solves `Lᵀ x = b`.
fn solve_upper(l: &[Row; N], b: &Row) -> Row {
    let mut x = [0.0; N];
    for i in (0..N).rev() {
        let sum: f64 = ((i + 1)..N).map(|k| l[k][i] * x[k]).sum();
        x[i] = (b[i] - sum) / l[i][i];
    }
    x
}

/// Solves `L Lᵀ x = b`.
fn solve(l: &[Row; N], b: &Row) -> Row {
    let mut y = [0.0; N];
    for i in 0..N {
        let sum: f64 = (0..i).map(|k| l[i][k] * y[k]).sum();
        y[i] = (b[i] - sum) / l[i][i];
    }
    solve_upper(l, &y)
}

/// Passed-over videos are plentiful. Scale them so together they never outweigh real choices.
fn passed_over_scale(examples: &[Example]) -> f64 {
    let sum = |passed: bool| -> f64 {
        examples
            .iter()
            .filter(|e| (e.kind == EventKind::PassedOver) == passed)
            .map(|e| e.weight)
            .sum()
    };
    let passed = sum(true);
    let choices = sum(false);
    if passed > choices {
        choices / passed
    } else {
        1.0
    }
}

/// Fits weights near [`STANDARD_WEIGHTS`]. Returns them with the Cholesky factor of the
/// posterior precision (how sure we are about each).
fn fit(examples: &[Example]) -> (Row, [Row; N]) {
    let scale = passed_over_scale(examples);
    let weight = |e: &Example| match e.kind {
        EventKind::PassedOver => e.weight * scale,
        _ => e.weight,
    };
    let loss = |w: &Row| -> f64 {
        let fit: f64 = examples
            .iter()
            .map(|e| {
                let z = dot(w, &e.row);
                // log(1 + e^z) - y z, written to stay finite for large |z|.
                weight(e) * (z.max(0.0) + (-z.abs()).exp().ln_1p() - e.enjoyed * z)
            })
            .sum();
        let hold: f64 = (0..N)
            .map(|i| 0.5 * precision(i) * (w[i] - STANDARD_WEIGHTS[i]).powi(2))
            .sum();
        fit + hold
    };
    let hessian = |w: &Row| {
        let mut h = [[0.0; N]; N];
        for (i, row) in h.iter_mut().enumerate() {
            row[i] = precision(i);
        }
        for e in examples {
            let p = sigmoid(dot(w, &e.row));
            let c = weight(e) * p * (1.0 - p);
            for i in 0..N {
                for j in 0..N {
                    h[i][j] += c * e.row[i] * e.row[j];
                }
            }
        }
        h
    };
    let start_factor = || {
        let mut l = [[0.0; N]; N];
        for (i, row) in l.iter_mut().enumerate() {
            row[i] = precision(i).sqrt();
        }
        l
    };

    let mut w = STANDARD_WEIGHTS;
    let mut current = loss(&w);
    for _ in 0..20 {
        let mut gradient = [0.0; N];
        for (i, g) in gradient.iter_mut().enumerate() {
            *g = precision(i) * (w[i] - STANDARD_WEIGHTS[i]);
        }
        for e in examples {
            let miss = weight(e) * (sigmoid(dot(&w, &e.row)) - e.enjoyed);
            for (g, x) in gradient.iter_mut().zip(&e.row) {
                *g += miss * x;
            }
        }
        let Some(l) = cholesky(&hessian(&w)) else {
            return (STANDARD_WEIGHTS, start_factor());
        };
        let step = solve(&l, &gradient);
        let mut size = 1.0;
        let mut improved = false;
        for _ in 0..12 {
            let mut next = w;
            for (n, s) in next.iter_mut().zip(&step) {
                *n -= size * s;
            }
            let value = loss(&next);
            if value.is_finite() && value < current {
                improved = current - value > 1e-9;
                w = next;
                current = value;
                break;
            }
            size *= 0.5;
        }
        if !improved {
            break;
        }
    }
    let factor = cholesky(&hessian(&w)).unwrap_or_else(start_factor);
    (w, factor)
}

// ---------------------------------------------------------------------------------------------
// Does it actually predict better?
// ---------------------------------------------------------------------------------------------

/// One ranker's result on held-out examples.
struct Placing {
    /// Chance that a random enjoyed video is scored above a random disliked one (ties half).
    auc: f64,
    /// For each enjoyed video, the share of disliked ones scored below it.
    good: Vec<f64>,
    /// For each disliked video, the share of enjoyed ones scored above it.
    bad: Vec<f64>,
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len() as f64
}

/// `None` when either side has too few examples to say anything.
fn placing(scored: &[(f64, bool)]) -> Option<Placing> {
    let side = |want: bool| -> Vec<f64> {
        scored
            .iter()
            .filter(|(_, good)| *good == want)
            .map(|(score, _)| *score)
            .collect()
    };
    let (good, bad) = (side(true), side(false));
    if good.len() < MIN_PER_SIDE || bad.len() < MIN_PER_SIDE {
        return None;
    }
    let sorted = |values: &[f64]| {
        let mut out = values.to_vec();
        out.sort_by(f64::total_cmp);
        out
    };
    // Share of `among` below `x`, ties counting half.
    let below = |among: &[f64], x: f64| {
        let less = among.partition_point(|v| *v < x);
        let up_to = among.partition_point(|v| *v <= x);
        (less + up_to) as f64 / (2 * among.len()) as f64
    };
    let (good_sorted, bad_sorted) = (sorted(&good), sorted(&bad));
    let good: Vec<f64> = good.iter().map(|x| below(&bad_sorted, *x)).collect();
    let bad: Vec<f64> = bad.iter().map(|x| 1.0 - below(&good_sorted, *x)).collect();
    Some(Placing {
        auc: mean(&good),
        good,
        bad,
    })
}

/// How a challenger did against what it wants to replace. Both false: too close to call, or
/// not enough to go on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Verdict {
    wins: bool,
    behind: bool,
}

impl Verdict {
    fn new(auc: f64, lead: f64, error: f64) -> Self {
        Self {
            wins: auc >= MIN_AUC && lead > 0.0 && lead >= WIN_ERRORS * error,
            behind: lead < 0.0,
        }
    }
}

/// Squared standard error of the mean.
fn mean_error(values: &[f64]) -> f64 {
    let centre = mean(values);
    let n = values.len() as f64;
    values.iter().map(|v| (v - centre).powi(2)).sum::<f64>() / (n * (n - 1.0))
}

/// Compares two rankings of the same examples: DeLong's paired comparison, which accounts for
/// both being judged on the same few videos.
fn compare_outcomes(ours: &[(f64, bool)], theirs: &[(f64, bool)]) -> Verdict {
    let (Some(ours), Some(theirs)) = (placing(ours), placing(theirs)) else {
        return Verdict::default();
    };
    let gaps = |a: &[f64], b: &[f64]| -> Vec<f64> { a.iter().zip(b).map(|(x, y)| x - y).collect() };
    let error = (mean_error(&gaps(&ours.good, &theirs.good))
        + mean_error(&gaps(&ours.bad, &theirs.bad)))
    .sqrt();
    Verdict::new(ours.auc, ours.auc - theirs.auc, error)
}

/// One video in a slate: our score, the other ranking's score, and whether it was a good pick.
type Scored = (f64, f64, bool);

/// Compares two rankings within each slate, so only videos the person actually chose between
/// are held against each other.
fn compare_picks(slates: &[Vec<Scored>]) -> Verdict {
    let mut ours = Vec::new();
    let mut gaps = Vec::new();
    for slate in slates {
        let (mut our_wins, mut their_wins, mut pairs) = (0.0, 0.0, 0.0);
        let better = |a: f64, b: f64| if a == b { 0.5 } else { flag(a > b) };
        for good in slate.iter().filter(|v| v.2) {
            for bad in slate.iter().filter(|v| !v.2) {
                our_wins += better(good.0, bad.0);
                their_wins += better(good.1, bad.1);
                pairs += 1.0;
            }
        }
        if pairs > 0.0 {
            ours.push(our_wins / pairs);
            gaps.push((our_wins - their_wins) / pairs);
        }
    }
    if gaps.len() < MIN_SLATES {
        return Verdict::default();
    }
    Verdict::new(mean(&ours), mean(&gaps), mean_error(&gaps).sqrt())
}

/// Trains on the past and tests on what came next, four times over the newer half. `examples`
/// are in the order the person decided, slates together.
fn compare(examples: &[Example]) -> Report {
    let n = examples.len();
    let mut report = Report {
        examples: examples
            .iter()
            .filter(|e| e.kind != EventKind::PassedOver)
            .count(),
        ..Report::default()
    };
    if report.examples < MIN_EXAMPLES {
        return report;
    }
    // Never train on one half of a slate and test on the other.
    let boundary = |eighths: usize| {
        let mut at = n * eighths / 8;
        while at > 0
            && at < n
            && examples[at].slate.is_some()
            && examples[at].slate == examples[at - 1].slate
        {
            at += 1;
        }
        at
    };
    let (mut own, mut standard) = (Vec::new(), Vec::new());
    // Per slate: own against standard, own against YouTube, standard against YouTube.
    let mut picks: HashMap<usize, [Vec<Scored>; 3]> = HashMap::new();
    for fold in 0..4 {
        let (from, to) = (boundary(4 + fold), boundary(5 + fold));
        let (weights, _) = fit(&examples[..from]);
        for e in &examples[from..to] {
            let row = e.page_row();
            let scores = (dot(&weights, &row), dot(&STANDARD_WEIGHTS, &row));
            if e.kind == EventKind::Watched {
                own.push((scores.0, e.good()));
                standard.push((scores.1, e.good()));
            }
            let Some(slate) = e.slate else { continue };
            let slate = picks.entry(slate).or_default();
            slate[0].push((scores.0, scores.1, e.good()));
            if e.beside {
                let youtube = e.row[YOUTUBE];
                slate[1].push((dot(&weights, &e.row), youtube, e.good()));
                slate[2].push((dot(&STANDARD_WEIGHTS, &e.row), youtube, e.good()));
            }
        }
    }
    let picked = |which: usize| {
        let slates: Vec<_> = picks.values().map(|p| p[which].clone()).collect();
        compare_picks(&slates)
    };
    let (outcomes, choices) = (compare_outcomes(&own, &standard), picked(0));
    report.own_weights = (outcomes.wins && !choices.behind) || (choices.wins && !outcomes.behind);
    report.up_next = picked(if report.own_weights { 1 } else { 2 }).wins;
    report
}

// ---------------------------------------------------------------------------------------------
// Taste
// ---------------------------------------------------------------------------------------------

/// Everything learned about one person at one moment.
#[derive(Debug)]
pub struct Taste {
    state: State,
    subscribed: HashSet<String>,
    weights: Row,
    /// Cholesky factor of the posterior precision.
    certainty: [Row; N],
    pub report: Report,
    /// The fitted weights, whether or not they are in use.
    #[cfg(test)]
    own: Row,
}

/// Videos that were on screen together, so the person chose between them.
#[derive(Debug)]
struct Slate {
    /// The video whose related list this was. `None`: a page of suggestions.
    beside: Option<usize>,
    /// Members with their place in YouTube's list (0 for a page).
    members: Vec<(usize, usize)>,
}

/// Groups `events` (sorted by when they were chosen) into slates.
fn slates(events: &[Event], youtube: &YouTubeFacts) -> Vec<Slate> {
    let mut offers: HashMap<&str, Vec<(usize, usize)>> = HashMap::new();
    for (source, event) in events.iter().enumerate() {
        if event.kind != EventKind::Watched {
            continue;
        }
        let list = youtube.related.get(&event.facts.video_id);
        for (rank, id) in list.into_iter().flatten().enumerate() {
            offers.entry(id.as_str()).or_default().push((source, rank));
        }
    }
    let mut beside: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
    let mut pages: Vec<Slate> = Vec::new();
    let mut page_from_to = (0, 0);
    for (i, event) in events.iter().enumerate() {
        if event.kind == EventKind::Imported {
            continue;
        }
        // The latest video they had started before choosing this one, in the same sitting.
        let source = offers
            .get(event.facts.video_id.as_str())
            .into_iter()
            .flatten()
            .filter(|(s, _)| *s < i && event.chosen_at - events[*s].at <= SITTING_SECS)
            .max_by_key(|(s, _)| *s);
        if let Some((source, rank)) = source {
            beside.entry(*source).or_default().push((i, *rank));
        } else if event.suggested {
            let (from, to) = page_from_to;
            let same_page = pages.last_mut().filter(|_| {
                event.chosen_at - to <= SITTING_SECS
                    && event.chosen_at - from <= LONGEST_SITTING_SECS
            });
            if let Some(page) = same_page {
                page.members.push((i, 0));
                page_from_to.1 = event.chosen_at;
            } else {
                pages.push(Slate {
                    beside: None,
                    members: vec![(i, 0)],
                });
                page_from_to = (event.chosen_at, event.chosen_at);
            }
        }
    }
    pages.extend(beside.into_iter().map(|(source, members)| Slate {
        beside: Some(source),
        members,
    }));
    pages
}

/// One step of the replay.
enum Step {
    /// Describe a slate's videos with what is known now.
    Offer(usize),
    /// Describe one video nobody offered.
    Choose(usize),
    /// Take in how it went.
    Learn(usize),
}

/// Orders the replay: a video is described when it was chosen and learned from once its
/// outcome is known. A related list is described right after its own video is learned from,
/// and none of its videos is learned from before that.
fn replay(events: &[Event], slates: &[Slate]) -> Vec<(i64, Step)> {
    let mut slate_of: HashMap<usize, usize> = HashMap::new();
    for (at, slate) in slates.iter().enumerate() {
        slate_of.extend(slate.members.iter().map(|(i, _)| (*i, at)));
    }
    let mut steps: Vec<((i64, usize, u8), Step)> = Vec::new();
    let mut learned_at: Vec<i64> = Vec::with_capacity(events.len());
    for (i, event) in events.iter().enumerate() {
        let mut at = event.at.max(event.chosen_at);
        match slate_of.get(&i).map(|s| &slates[*s]) {
            // The source comes earlier in `events`, so its time is settled.
            Some(Slate {
                beside: Some(source),
                ..
            }) => at = at.max(learned_at[*source]),
            Some(_) => {}
            None if event.kind != EventKind::Imported => {
                steps.push(((event.chosen_at, i, 0), Step::Choose(i)));
            }
            None => {}
        }
        learned_at.push(at);
        steps.push(((at, i, 1), Step::Learn(i)));
    }
    for (at, slate) in slates.iter().enumerate() {
        let key = match slate.beside {
            Some(source) => (learned_at[source], source, 2),
            None => {
                let first = slate.members[0].0;
                (events[first].chosen_at, first, 0)
            }
        };
        steps.push((key, Step::Offer(at)));
    }
    steps.sort_by_key(|(key, _)| *key);
    steps
        .into_iter()
        .map(|((at, _, _), step)| (at, step))
        .collect()
}

impl Taste {
    /// Learns from `events` (any order). `subscriptions` maps channel id to when it was added.
    pub fn learn(
        mut events: Vec<Event>,
        subscriptions: &HashMap<String, i64>,
        youtube: &YouTubeFacts,
        now: i64,
    ) -> Self {
        for event in &mut events {
            event.at = event.at.clamp(0, now.max(0));
            event.chosen_at = event.chosen_at.clamp(0, event.at);
            event.enjoyed = event.enjoyed.clamp(0.0, 1.0);
        }
        events.sort_by(|a, b| {
            a.chosen_at
                .cmp(&b.chosen_at)
                .then_with(|| a.facts.video_id.cmp(&b.facts.video_id))
        });
        let slates = slates(&events, youtube);
        let mut state = State {
            now,
            ..State::default()
        };
        let mut examples = Vec::with_capacity(events.len());
        let describe = |state: &State, i: usize, at: i64| {
            let event: &Event = &events[i];
            let subscribed = subscriptions
                .get(&event.facts.channel_id)
                .is_some_and(|since| *since <= at);
            Example {
                row: state.features(&event.facts, subscribed, at),
                enjoyed: event.enjoyed,
                weight: event.weight,
                kind: event.kind,
                slate: None,
                beside: false,
            }
        };
        for (at, step) in replay(&events, &slates) {
            match step {
                Step::Choose(i) => examples.push(describe(&state, i, at)),
                Step::Offer(s) => {
                    let beside = slates[s].beside.is_some();
                    for (i, rank) in &slates[s].members {
                        let mut example = describe(&state, *i, at);
                        if beside {
                            example.row = beside_current(example.row, *rank);
                        }
                        example.row[OFFERED] = 1.0;
                        example.slate = Some(s);
                        example.beside = beside;
                        examples.push(example);
                    }
                }
                Step::Learn(i) => state.learn(&events[i], youtube),
            }
        }
        let report = compare(&examples);
        let (own, certainty) = fit(&examples);
        Self {
            state,
            subscribed: subscriptions.keys().cloned().collect(),
            weights: if report.own_weights {
                own
            } else {
                STANDARD_WEIGHTS
            },
            certainty,
            report,
            #[cfg(test)]
            own,
        }
    }

    fn row(&self, facts: &VideoFacts) -> Row {
        self.state.features(
            facts,
            self.subscribed.contains(&facts.channel_id),
            self.state.now,
        )
    }

    /// Estimated chance (`0..1`) that this person would enjoy the video.
    pub fn score(&self, facts: &VideoFacts) -> f64 {
        sigmoid(dot(&self.weights, &self.row(facts)))
    }

    /// Channels with more good than bad evidence, best first.
    pub fn favourite_channels(&self, limit: usize) -> Vec<String> {
        let mut channels: Vec<(&String, f64)> = self
            .state
            .channels
            .iter()
            .map(|(id, e)| (id, e.good - e.bad))
            .filter(|(_, lean)| *lean > 0.0)
            .collect();
        channels.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        channels
            .into_iter()
            .take(limit)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Ids related to videos this person enjoyed, strongest first.
    pub fn similar_ids(&self, limit: usize) -> Vec<String> {
        let mut ids: Vec<(&String, f64)> = self
            .state
            .similar
            .iter()
            .map(|(id, s)| (id, s.total))
            .collect();
        ids.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        ids.into_iter()
            .take(limit)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// The best of `related` (in YouTube's order) to autoplay, or `None` while YouTube's own
    /// order has not been beaten.
    pub fn up_next(&self, related: &[VideoFacts]) -> Option<String> {
        if !self.report.up_next {
            return None;
        }
        related
            .iter()
            .enumerate()
            .map(|(rank, facts)| {
                let row = beside_current(self.row(facts), rank);
                (dot(&self.weights, &row), &facts.video_id)
            })
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, id)| id.clone())
    }

    fn reason(&self, facts: &VideoFacts, row: &Row) -> (TubeForYouReason, Option<usize>) {
        let part = |i: usize| self.weights[i] * row[i];
        let source = self.state.similar.get(&facts.video_id).map(|s| s.source);
        let because = |source: usize| {
            let title = &self.state.sources[source];
            (!title.trim().is_empty()).then(|| TubeForYouReason::SimilarTo {
                title: title.clone(),
            })
        };
        let channel_part = part(CHANNEL) + part(SUBSCRIBED);
        if let Some(source) = source.filter(|_| part(SIMILAR) > channel_part) {
            if let Some(reason) = because(source) {
                return (reason, Some(source));
            }
        }
        if row[SUBSCRIBED] > 0.0 {
            return (TubeForYouReason::Subscribed, None);
        }
        if row[CHANNEL] > 0.0 {
            return (TubeForYouReason::WatchedChannel, None);
        }
        if let Some(source) = source {
            if let Some(reason) = because(source) {
                return (reason, Some(source));
            }
        }
        if row[NEW_CHANNEL] > 0.0 {
            return (TubeForYouReason::SomethingNew, None);
        }
        (TubeForYouReason::Other, None)
    }

    /// Orders candidates for the page: best first, spread across channels and sources, with
    /// regular places for channels this person has never watched. `seed` varies only which new
    /// channels get those places.
    pub fn arrange(&self, candidates: &[Candidate], seed: u64, limit: usize) -> Vec<Pick> {
        struct Ranked {
            index: usize,
            score: f64,
            row: Row,
            reason: TubeForYouReason,
            source: Option<usize>,
            passed_over: f64,
        }
        let mut pool: Vec<Ranked> = candidates
            .iter()
            .enumerate()
            .map(|(index, c)| {
                let row = self.row(&c.facts);
                let passed_over = PASSED_OVER_FACTOR.powi(c.passed_over.min(30) as i32);
                let (reason, source) = self.reason(&c.facts, &row);
                Ranked {
                    index,
                    score: sigmoid(dot(&self.weights, &row)) * passed_over,
                    row,
                    reason,
                    source,
                    passed_over,
                }
            })
            .collect();
        pool.sort_by(|a, b| {
            b.score.total_cmp(&a.score).then_with(|| {
                candidates[a.index]
                    .facts
                    .video_id
                    .cmp(&candidates[b.index].facts.video_id)
            })
        });

        let mut random = Random(seed);
        let mut picked: Vec<Pick> = Vec::new();
        let mut placed: Vec<(usize, Option<usize>)> = Vec::new();
        while picked.len() < limit && !pool.is_empty() {
            let channel_of = |s: &Ranked| candidates[s.index].facts.channel_id.as_str();
            let window = &placed[placed.len().saturating_sub(CHANNEL_WINDOW - 1)..];
            let spread = |s: &Ranked| {
                let channel = channel_of(s);
                let same_channel = window
                    .iter()
                    .filter(|(i, _)| candidates[*i].facts.channel_id == channel)
                    .count();
                let same_source = s.source.map_or(0, |source| {
                    window.iter().filter(|(_, w)| *w == Some(source)).count()
                });
                same_channel < MAX_PER_CHANNEL && same_source < MAX_PER_SOURCE
            };
            let not_adjacent = |s: &Ranked| {
                window
                    .last()
                    .is_none_or(|(i, _)| candidates[*i].facts.channel_id != channel_of(s))
            };

            let explore = (picked.len() + 1).is_multiple_of(EXPLORE_EVERY);
            let new_channel = explore
                .then(|| {
                    // Draw one plausible version of this person's taste and trust it once, so
                    // new channels get a turn in proportion to how unsure we still are.
                    let noise: Row = std::array::from_fn(|_| random.normal());
                    let nudge = solve_upper(&self.certainty, &noise);
                    let drawn: Row = std::array::from_fn(|i| self.weights[i] + nudge[i]);
                    pool.iter()
                        .enumerate()
                        .filter(|(_, s)| s.row[NEW_CHANNEL] > 0.0 && not_adjacent(s))
                        .map(|(at, s)| (at, sigmoid(dot(&drawn, &s.row)) * s.passed_over))
                        .max_by(|a, b| a.1.total_cmp(&b.1))
                        .map(|(at, _)| at)
                })
                .flatten();
            let at = new_channel
                .or_else(|| pool.iter().position(|s| spread(s) && not_adjacent(s)))
                .or_else(|| pool.iter().position(not_adjacent))
                .unwrap_or(0);
            let chosen = pool.remove(at);
            placed.push((chosen.index, chosen.source));
            picked.push(Pick {
                index: chosen.index,
                reason: if new_channel.is_some() {
                    TubeForYouReason::SomethingNew
                } else {
                    chosen.reason
                },
            });
        }
        picked
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Candidate {
    pub facts: VideoFacts,
    /// Times it was shown to this person without being opened.
    pub passed_over: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pick {
    /// Index into the candidates given to [`Taste::arrange`].
    pub index: usize,
    pub reason: TubeForYouReason,
}

/// SplitMix64: small, seedable and good enough to pick which new channel gets a turn.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `(0, 1]`.
    fn unit(&mut self) -> f64 {
        ((self.next() >> 11) + 1) as f64 / (1u64 << 53) as f64
    }

    fn normal(&mut self) -> f64 {
        (-2.0 * self.unit().ln()).sqrt() * (std::f64::consts::TAU * self.unit()).cos()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;
    const HOUR: i64 = 3_600;

    fn facts(id: &str, channel: &str, title: &str) -> VideoFacts {
        VideoFacts {
            video_id: id.into(),
            channel_id: channel.into(),
            title: title.into(),
            duration_secs: Some(600),
            ..VideoFacts::default()
        }
    }

    fn choice(facts: VideoFacts, hours_ago: i64, enjoyed: f64) -> Event {
        event(facts, NOW - hours_ago * HOUR, enjoyed, EventKind::Watched)
    }

    fn event(facts: VideoFacts, at: i64, enjoyed: f64, kind: EventKind) -> Event {
        Event {
            facts,
            chosen_at: at,
            at,
            enjoyed,
            weight: 1.0,
            kind,
            suggested: false,
        }
    }

    fn learn(events: Vec<Event>, related: &YouTubeFacts) -> Taste {
        Taste::learn(events, &HashMap::new(), related, NOW)
    }

    fn lists(lists: &[(&str, &[&str])]) -> YouTubeFacts {
        YouTubeFacts {
            related: lists
                .iter()
                .map(|(source, ids)| {
                    let ids = ids.iter().map(|id| id.to_string()).collect();
                    (source.to_string(), ids)
                })
                .collect(),
            ..YouTubeFacts::default()
        }
    }

    fn arrange(taste: &Taste, videos: &[VideoFacts], limit: usize) -> Vec<Pick> {
        let candidates: Vec<Candidate> = videos
            .iter()
            .map(|f| Candidate {
                facts: f.clone(),
                passed_over: 0,
            })
            .collect();
        taste.arrange(&candidates, 7, limit)
    }

    /// Someone who loves Shorts and drops everything else: the opposite of the standard start.
    fn shorts_fan(count: usize) -> Vec<Event> {
        (0..count)
            .map(|i| {
                let short = i % 2 == 0;
                let mut f = facts(&format!("v{i}"), &format!("ch{i}"), "");
                f.kind = if short {
                    TubeVideoKind::Short
                } else {
                    TubeVideoKind::Video
                };
                choice(f, (count - i) as i64, flag(short))
            })
            .collect()
    }

    #[test]
    fn a_finished_channel_ranks_above_an_abandoned_one() {
        let taste = learn(
            vec![
                choice(facts("a1", "good", "Tide pools"), 30, 1.0),
                choice(facts("a2", "good", "Kelp forests"), 20, 1.0),
                choice(facts("b1", "bad", "Prank calls"), 10, 0.0),
            ],
            &YouTubeFacts::default(),
        );
        let good = taste.score(&facts("n1", "good", "Coral"));
        let unknown = taste.score(&facts("n2", "other", "Coral"));
        let bad = taste.score(&facts("n3", "bad", "Coral"));
        assert!(good > unknown && unknown > bad, "{good} {unknown} {bad}");
        assert_eq!(taste.favourite_channels(5), vec!["good".to_string()]);
    }

    #[test]
    fn old_taste_fades() {
        let score_after = |hours: i64| {
            learn(
                vec![choice(facts("a", "ch", ""), hours, 1.0)],
                &YouTubeFacts::default(),
            )
            .score(&facts("n", "ch", ""))
        };
        assert!(score_after(1) > score_after(24 * 60));
        assert!(score_after(24 * 60) > score_after(24 * 365));
    }

    #[test]
    fn related_lists_pull_up_and_push_down_and_explain_themselves() {
        let related = lists(&[("liked", &["near"]), ("left", &["avoid"])]);
        let taste = learn(
            vec![
                choice(facts("liked", "c1", "Night trains"), 3, 1.0),
                choice(facts("left", "c2", "Loud reactions"), 2, 0.0),
            ],
            &related,
        );
        let near = taste.score(&facts("near", "c3", ""));
        let plain = taste.score(&facts("plain", "c4", ""));
        let avoid = taste.score(&facts("avoid", "c5", ""));
        assert!(near > plain && plain > avoid, "{near} {plain} {avoid}");
        assert_eq!(taste.similar_ids(5), vec!["near".to_string()]);
        let picks = arrange(&taste, &[facts("near", "c3", "")], 1);
        assert_eq!(
            picks[0].reason,
            TubeForYouReason::SimilarTo {
                title: "Night trains".into()
            }
        );
    }

    #[test]
    fn channels_youtube_relates_to_a_liked_one_rank_higher() {
        let mut youtube = lists(&[("liked", &["x1", "own"]), ("left", &["y1"])]);
        for (id, channel) in [("x1", "neighbour"), ("own", "c1"), ("y1", "avoid")] {
            youtube.channels.insert(id.into(), channel.into());
        }
        let taste = learn(
            vec![
                choice(facts("liked", "c1", ""), 3, 1.0),
                choice(facts("left", "c2", ""), 2, 0.0),
            ],
            &youtube,
        );
        // None of these videos is in a related list itself; only their channels are.
        let near = taste.score(&facts("n1", "neighbour", ""));
        let plain = taste.score(&facts("n2", "stranger", ""));
        let avoid = taste.score(&facts("n3", "avoid", ""));
        assert!(near > plain && plain > avoid, "{near} {plain} {avoid}");
        // A channel is not its own neighbour.
        assert!(!taste.state.similar_channels.contains_key("c1"));
    }

    #[test]
    fn youtube_tags_teach_topics_the_title_does_not_name() {
        let mut youtube = YouTubeFacts::default();
        youtube.tags.insert(
            "a".into(),
            vec!["Mechanical keyboards".into(), "review".into()],
        );
        let events = || vec![choice(facts("a", "c1", "This changed everything"), 3, 1.0)];
        let candidate = facts("n", "c2", "Quiet keyboards compared");
        let with_tags = learn(events(), &youtube).score(&candidate);
        let without = learn(events(), &YouTubeFacts::default()).score(&candidate);
        assert!(with_tags > without, "{with_tags} {without}");
    }

    #[test]
    fn a_video_doing_well_for_its_channel_ranks_higher() {
        let taste = learn(Vec::new(), &YouTubeFacts::default());
        let video = |views: u64, usual: Option<u64>, days_old: i64| {
            let mut f = facts("n", "ch", "");
            f.views = Some(views);
            f.usual_views = usual;
            f.published_at = Some(NOW - days_old * 24 * HOUR);
            taste.score(&f)
        };
        let typical = video(50_000, Some(50_000), 30);
        assert!(video(50_000, Some(5_000), 30) > typical);
        assert!(video(50_000, Some(500_000), 30) < typical);
        assert_eq!(video(50_000, None, 30), typical);
        // A new upload has not had time to collect views, so it is not marked down for it.
        assert_eq!(
            video(50_000, Some(500_000), 1),
            video(50_000, Some(50_000), 1)
        );
    }

    #[test]
    fn learns_how_much_to_follow_youtubes_order() {
        // Always takes YouTube's first suggestion; nothing else tells the two apart.
        let (mut events, youtube) = sittings(60);
        for e in &mut events {
            e.enjoyed = flag(!e.facts.video_id.starts_with('g'));
            e.facts.channel_id = format!("c-{}", e.facts.video_id);
        }
        let taste = learn(events, &youtube);
        assert!(
            taste.own[YOUTUBE] > STANDARD_WEIGHTS[YOUTUBE],
            "{:?}",
            taste.own
        );
    }

    #[test]
    fn imports_shape_taste_but_are_not_examples() {
        let mut events: Vec<Event> = (0..100)
            .map(|i| choice(facts(&format!("v{i}"), "ch", ""), 500 + i, 1.0))
            .collect();
        for e in &mut events {
            e.kind = EventKind::Imported;
        }
        let taste = learn(events, &YouTubeFacts::default());
        assert_eq!(taste.report, Report::default());
        assert!(taste.score(&facts("n", "ch", "")) > taste.score(&facts("n", "zz", "")));
    }

    #[test]
    fn own_weights_need_enough_examples_and_a_win() {
        let few = learn(shorts_fan(MIN_EXAMPLES - 2), &YouTubeFacts::default());
        assert!(!few.report.own_weights);
        assert_eq!(few.weights, STANDARD_WEIGHTS);

        let many = learn(shorts_fan(120), &YouTubeFacts::default());
        assert!(many.report.own_weights, "{:?}", many.report);
        assert!(many.weights[SHORT] > 0.0, "{:?}", many.weights);
        let mut short = facts("n1", "x", "");
        short.kind = TubeVideoKind::Short;
        assert!(many.score(&short) > many.score(&facts("n2", "y", "")));
    }

    /// Weeks of realistic use: a page of suggestions, then related lists, now and then a search.
    /// Event times are those the server records: cards count as seen soon after they appear,
    /// a played video is timed by its last progress report.
    struct Viewer {
        days: usize,
        channels: u64,
        /// How much they like a video. `None`: every choice and every outcome is a coin toss.
        likes: Option<fn(&VideoFacts) -> bool>,
    }

    impl Viewer {
        fn events(&self, seed: u64) -> (Vec<Event>, YouTubeFacts) {
            let random = &mut Random(seed);
            let mut events = Vec::new();
            let mut youtube = YouTubeFacts::default();
            let mut count = 0;
            let mut video = |random: &mut Random, channels: u64, prefix: &str| {
                count += 1;
                let channel = format!("{prefix}{}", random.next() % channels);
                let mut f = facts(&format!("v{count}"), &channel, "");
                f.title = format!("topic{} item{}", random.next() % 12, random.next() % 40);
                if random.unit() < 0.15 {
                    f.kind = TubeVideoKind::Short;
                }
                f.duration_secs = Some([120, 600, 900, 2_400][(random.next() % 4) as usize]);
                f.views = Some(10u64.pow(3 + (random.next() % 4) as u32));
                f.published_at = Some(NOW - (random.next() % 90) as i64 * 24 * HOUR);
                f
            };
            for day in 0..self.days {
                let mut t = NOW - (self.days - day) as i64 * 24 * HOUR;
                let watch = |events: &mut Vec<Event>, random: &mut Random, f, t: i64, s| {
                    let enjoyed = match self.likes {
                        Some(likes) => flag(likes(&f) == (random.unit() < 0.9)),
                        None => flag(random.unit() < 0.6),
                    };
                    let mut e = event(f, t + 600, enjoyed, EventKind::Watched);
                    e.chosen_at = t;
                    e.suggested = s;
                    events.push(e);
                };
                let choose = |random: &mut Random, cards: &[VideoFacts]| match self.likes {
                    Some(likes) if random.unit() < 0.9 => cards.iter().position(likes).unwrap_or(0),
                    _ => (random.next() % cards.len() as u64) as usize,
                };
                let pass = |events: &mut Vec<Event>, f: &VideoFacts, t: i64| {
                    let mut e = event(f.clone(), t, 0.0, EventKind::PassedOver);
                    e.weight = 0.12;
                    e.suggested = true;
                    events.push(e);
                };
                if random.unit() < 0.4 {
                    let found = video(random, 20, "s");
                    watch(&mut events, random, found, t, false);
                    t += 2 * HOUR;
                }
                let page: Vec<VideoFacts> =
                    (0..12).map(|_| video(random, self.channels, "c")).collect();
                let picked = choose(random, &page);
                for (_, f) in page.iter().enumerate().filter(|(i, _)| *i != picked) {
                    pass(&mut events, f, t + 5);
                }
                let mut current = page[picked].clone();
                watch(&mut events, random, current.clone(), t + 20, true);
                for _ in 0..2 {
                    t += 640;
                    let list: Vec<VideoFacts> =
                        (0..20).map(|_| video(random, self.channels, "c")).collect();
                    for f in &list {
                        youtube
                            .channels
                            .insert(f.video_id.clone(), f.channel_id.clone());
                    }
                    youtube.related.insert(
                        current.video_id.clone(),
                        list.iter().map(|f| f.video_id.clone()).collect(),
                    );
                    let seen = &list[..8];
                    let picked = choose(random, seen);
                    for (_, f) in seen.iter().enumerate().filter(|(i, _)| *i != picked) {
                        pass(&mut events, f, t - 600);
                    }
                    current = seen[picked].clone();
                    watch(&mut events, random, current.clone(), t, true);
                }
            }
            (events, youtube)
        }

        /// How many of `runs` people like this get their own weights, and an autoplay pick.
        fn unlocked(&self, runs: u64) -> (usize, usize) {
            let (mut own, mut next) = (0, 0);
            for seed in 0..runs {
                let (events, youtube) = self.events(seed * 7_919 + 1);
                let report = learn(events, &youtube).report;
                own += usize::from(report.own_weights);
                next += usize::from(report.up_next);
            }
            println!("{} days: own {own}, up next {next} of {runs}", self.days);
            (own, next)
        }
    }

    #[test]
    fn coin_tosses_unlock_nothing() {
        for (days, channels) in [(30, 60), (60, 60), (100, 300)] {
            let viewer = Viewer {
                days,
                channels,
                likes: None,
            };
            let (own, next) = viewer.unlocked(10);
            assert!(own <= 1 && next <= 1, "own {own}, up next {next} of 10");
        }
    }

    #[test]
    fn a_clear_taste_unlocks_an_autoplay_pick() {
        let viewer = Viewer {
            days: 60,
            channels: 60,
            likes: Some(|f| f.channel_id.len() == 2),
        };
        let (_, next) = viewer.unlocked(5);
        assert_eq!(next, 5);
        // The opposite of the standard start, so only own weights can follow it.
        let viewer = Viewer {
            days: 60,
            channels: 300,
            likes: Some(|f| f.kind == TubeVideoKind::Short),
        };
        let (own, _) = viewer.unlocked(5);
        assert_eq!(own, 5);
    }

    #[test]
    fn everything_in_a_slate_is_described_at_the_same_moment() {
        // They watched "s", saw f and g beside it, passed f over and opened g.
        let mut source = event(facts("s", "c0", ""), NOW - 9_000, 1.0, EventKind::Watched);
        source.chosen_at = NOW - 10_000;
        let passed = event(
            facts("f", "c1", ""),
            NOW - 9_990,
            0.0,
            EventKind::PassedOver,
        );
        let mut opened = event(facts("g", "c2", ""), NOW - 8_000, 1.0, EventKind::Watched);
        opened.chosen_at = NOW - 8_990;
        let youtube = lists(&[("s", &["f", "g"])]);
        let mut events = vec![source, passed, opened];
        events.sort_by_key(|e| e.chosen_at);
        let slates = slates(&events, &youtube);
        assert_eq!(slates.len(), 1);
        assert_eq!(slates[0].members, vec![(1, 0), (2, 1)]);
        let steps: Vec<(i64, String)> = replay(&events, &slates)
            .into_iter()
            .map(|(at, step)| {
                let step = match step {
                    Step::Offer(s) => format!("offer {s}"),
                    Step::Choose(i) => format!("choose {i}"),
                    Step::Learn(i) => format!("learn {i}"),
                };
                (at, step)
            })
            .collect();
        let expected = [
            (NOW - 10_000, "choose 0"),
            (NOW - 9_000, "learn 0"),
            (NOW - 9_000, "offer 0"),
            (NOW - 9_000, "learn 1"),
            (NOW - 8_000, "learn 2"),
        ];
        assert_eq!(steps, expected.map(|(at, step)| (at, step.to_string())));
    }

    #[test]
    fn suggestions_seen_in_one_sitting_form_one_slate() {
        let card = |id: &str, at: i64, suggested: bool| {
            let mut e = event(facts(id, "c", ""), at, 0.0, EventKind::PassedOver);
            e.suggested = suggested;
            e
        };
        let events = vec![
            card("a", 0, true),
            card("b", 60, true),
            card("found by search", 90, false),
            card("c", 120, true),
            card("d", 120 + SITTING_SECS + 1, true),
        ];
        let slates = slates(&events, &YouTubeFacts::default());
        let members: Vec<Vec<usize>> = slates
            .iter()
            .map(|s| s.members.iter().map(|(i, _)| *i).collect())
            .collect();
        assert_eq!(members, vec![vec![0, 1, 3], vec![4]]);
    }

    /// Pairs of sittings where the person always skips YouTube's first suggestion for the
    /// channel they like.
    fn sittings(count: usize) -> (Vec<Event>, YouTubeFacts) {
        let mut events = Vec::new();
        let mut related = YouTubeFacts::default();
        for i in 0..count {
            let ago = ((count - i) * 24) as i64;
            let source = format!("s{i}");
            let (first, second) = (format!("f{i}"), format!("g{i}"));
            related
                .related
                .insert(source.clone(), vec![first.clone(), second.clone()]);
            events.push(choice(facts(&source, "src", ""), ago, 1.0));
            for (minutes, id, channel, enjoyed) in
                [(10, first, "dull", 0.0), (20, second, "fun", 1.0)]
            {
                let mut e = choice(facts(&id, channel, ""), ago, enjoyed);
                e.chosen_at += minutes * 60;
                e.at += minutes * 60 + 300;
                events.push(e);
            }
        }
        (events, related)
    }

    #[test]
    fn up_next_waits_until_it_beats_youtubes_order() {
        let next = [facts("n1", "dull", ""), facts("n2", "fun", "")];

        let (events, related) = sittings(4);
        let early = learn(events, &related);
        assert!(!early.report.up_next);
        assert_eq!(early.up_next(&next), None);

        let (events, related) = sittings(60);
        let later = learn(events, &related);
        assert!(later.report.up_next, "{:?}", later.report);
        assert_eq!(later.up_next(&next).as_deref(), Some("n2"));
        assert_eq!(later.up_next(&[]), None);
    }

    #[test]
    fn passed_over_videos_never_outweigh_choices() {
        let mut events = vec![choice(facts("a", "ch", ""), 400, 1.0)];
        for i in 0..300 {
            let mut e = choice(facts(&format!("p{i}"), "zz", ""), 300 - i, 0.0);
            e.kind = EventKind::PassedOver;
            e.weight = 0.6;
            events.push(e);
        }
        let taste = learn(events, &YouTubeFacts::default());
        assert_eq!(taste.report.examples, 1);
        assert!(taste.score(&facts("n", "ch", "")) > taste.score(&facts("n", "zz", "")));
    }

    #[test]
    fn page_spreads_channels_and_keeps_places_for_new_ones() {
        let mut events = Vec::new();
        for c in 0..6 {
            for i in 0..5 {
                events.push(choice(
                    facts(&format!("w{c}{i}"), &format!("ch{c}"), ""),
                    10 + i,
                    1.0,
                ));
            }
        }
        let taste = learn(events, &YouTubeFacts::default());
        let mut videos = Vec::new();
        for c in 0..6 {
            for i in 0..10 {
                videos.push(facts(&format!("k{c}{i}"), &format!("ch{c}"), ""));
            }
        }
        for i in 0..10 {
            videos.push(facts(&format!("new{i}"), &format!("fresh{i}"), ""));
        }
        let picks = arrange(&taste, &videos, 24);
        assert_eq!(picks.len(), 24);
        let channels: Vec<&str> = picks
            .iter()
            .map(|p| videos[p.index].channel_id.as_str())
            .collect();
        assert!(channels.windows(2).all(|w| w[0] != w[1]), "{channels:?}");
        for (place, pick) in picks.iter().enumerate() {
            let new = videos[pick.index].channel_id.starts_with("fresh");
            assert_eq!(new, (place + 1) % EXPLORE_EVERY == 0, "place {place}");
            assert_eq!(new, pick.reason == TubeForYouReason::SomethingNew);
        }
        let unique: HashSet<usize> = picks.iter().map(|p| p.index).collect();
        assert_eq!(unique.len(), picks.len());
    }

    #[test]
    fn one_channel_still_fills_the_page() {
        let taste = learn(Vec::new(), &YouTubeFacts::default());
        let videos: Vec<VideoFacts> = (0..5)
            .map(|i| facts(&format!("v{i}"), "only", ""))
            .collect();
        assert_eq!(arrange(&taste, &videos, 10).len(), 5);
        assert!(arrange(&taste, &[], 10).is_empty());
    }

    #[test]
    fn passing_over_a_video_lowers_it() {
        let taste = learn(Vec::new(), &YouTubeFacts::default());
        let candidates = [
            Candidate {
                facts: facts("a", "c1", ""),
                passed_over: 3,
            },
            Candidate {
                facts: facts("b", "c2", ""),
                passed_over: 0,
            },
        ];
        assert_eq!(taste.arrange(&candidates, 1, 2)[0].index, 1);
    }

    #[test]
    fn titles_become_useful_words() {
        assert_eq!(
            topic_words(["The BEST Sourdough — bread 2026: sourdough, how to!"]),
            vec!["best", "sourdough", "bread"]
        );
        assert!(topic_words([""]).is_empty());
    }

    #[test]
    fn placing_counts_ties_as_half_and_needs_both_sides() {
        let auc = |scored: &[(f64, bool)]| placing(scored).map(|p| p.auc);
        let mut scored: Vec<(f64, bool)> = (0..8).map(|i| (i as f64, false)).collect();
        assert_eq!(auc(&scored), None);
        scored.extend((0..8).map(|i| (10.0 + i as f64, true)));
        assert_eq!(auc(&scored), Some(1.0));
        let tied: Vec<(f64, bool)> = (0..16).map(|i| (0.0, i % 2 == 0)).collect();
        assert_eq!(auc(&tied), Some(0.5));
    }

    #[test]
    fn a_win_has_to_be_clear() {
        let perfect: Vec<(f64, bool)> = (0..40).map(|i| (flag(i % 2 == 0), i % 2 == 0)).collect();
        let coin: Vec<(f64, bool)> = (0..40).map(|i| (0.0, i % 2 == 0)).collect();
        let beats = |a: &[(f64, bool)], b: &[(f64, bool)]| compare_outcomes(a, b).wins;
        assert!(beats(&perfect, &coin));
        assert!(!beats(&coin, &perfect));
        assert!(compare_outcomes(&coin, &perfect).behind);
        assert_eq!(compare_outcomes(&perfect, &perfect), Verdict::default());
        // One lucky swap out of forty is not a win.
        let mut nearly = perfect.clone();
        nearly[0].0 = 0.0;
        assert!(!beats(&perfect, &nearly));

        let slate = |ours: f64| vec![(ours, 0.0, true), (0.5, 1.0, false)];
        assert_eq!(
            compare_picks(&vec![slate(1.0); MIN_SLATES - 1]),
            Verdict::default()
        );
        assert!(compare_picks(&vec![slate(1.0); MIN_SLATES]).wins);
        // Slates without a choice in them say nothing.
        assert_eq!(
            compare_picks(&vec![vec![(1.0, 0.0, true)]; 50]),
            Verdict::default()
        );
    }

    #[test]
    fn extreme_inputs_stay_finite() {
        let mut ancient = choice(facts("old", "ch", "x"), 0, 1.0);
        ancient.at = NOW - 40 * 365 * 24 * HOUR;
        ancient.chosen_at = i64::MIN;
        let mut future = choice(facts("future", "ch", "x"), 0, 0.0);
        future.at = NOW + 1_000_000;
        future.chosen_at = i64::MAX;
        future.facts.views = Some(u64::MAX);
        future.facts.usual_views = Some(0);
        future.facts.duration_secs = Some(u64::MAX);
        future.facts.published_at = Some(i64::MAX);
        let taste = learn(vec![ancient, future.clone()], &YouTubeFacts::default());
        assert!(taste.score(&future.facts).is_finite());
    }
}
