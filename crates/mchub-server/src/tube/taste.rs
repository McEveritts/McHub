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
//! 1. Events (finished, left early, liked, "Not interested", passed over) are replayed in time
//!    order into a running [`State`] of what is known about the person.
//! 2. A small logistic regression starts at fixed [`STANDARD_WEIGHTS`] and is pulled towards
//!    this person's choices, so little evidence means little change.
//! 3. Whenever suggestions are on screen, what each ranking thinks of them is written down
//!    ([`Taste::predict`]) before the person chooses. Only those notes decide which ranking is
//!    used: the person's own weights once they have foreseen their picks better than the
//!    standard ones ([`Report::own_weights`]), and an autoplay pick once it has beaten
//!    YouTube's own order ([`Report::up_next`]). Judging from history instead does not work:
//!    what is stored about a video keeps changing after the choice, and gives it away.
//!
//! Weights are never stored. They are worked out from the events and notes, so deleting history
//! or resetting forgets them completely.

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

/// Fewest choices before a person's own weights are considered.
const MIN_EXAMPLES: usize = 40;
/// Fewest slates with both a good pick and something passed over before a ranking can win.
const MIN_SLATES: usize = 15;
/// Only the latest slates count, so a win can be lost again.
const MAX_SLATES: usize = 150;
/// The winner must put good picks above the rest at least this often (0.5 is a coin toss).
const MIN_AUC: f64 = 0.6;
/// How many standard errors a challenger must win by. Stricter than a one-off 95% test (1.6)
/// because the question is asked again and again as notes come in.
const WIN_ERRORS: f64 = 2.3;
/// Cards seen this close together were seen in one go.
const SITTING_SECS: i64 = 30 * 60;

/// How much passing a card over says, compared with watching a video.
const PASSED_OVER_WEIGHT: f64 = 0.12;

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
    /// It was on screen and they passed it over. Learned from its [`Offer`], not as a choice.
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
    /// There is an [`Offer`] for this choice, which describes it better.
    pub offered: bool,
}

/// A card that was on screen, what was predicted about it at that moment, and what came of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Offer {
    pub at: i64,
    /// The video whose related list it was in. Empty: a page of suggestions.
    pub beside: String,
    /// Which learned taste made the prediction. Only predictions of the same one compare.
    pub taste: i64,
    pub prediction: Prediction,
    /// How much they enjoyed it, if they picked it here. `None`: passed over.
    pub enjoyed: Option<f64>,
}

/// What each ranking made of a card before the person chose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Prediction {
    row: Row,
    /// Score by the person's own weights, in use or not, leaving out YouTube's order...
    own: f64,
    /// ...and what they make of that order.
    own_order: f64,
}

/// Changes whenever the meaning of a [`Row`] does, so older notes are ignored.
const ROW_VERSION: &str = "1";

impl Prediction {
    pub fn encode(&self) -> String {
        let mut out = ROW_VERSION.to_string();
        for value in [self.own, self.own_order].iter().chain(&self.row) {
            // Four decimals are plenty, and zeros are common.
            let short = format!("{value:.4}");
            out.push(' ');
            out.push_str(short.trim_end_matches('0').trim_end_matches('.'));
        }
        out
    }

    pub fn decode(raw: &str) -> Option<Self> {
        let mut parts = raw.split(' ');
        if parts.next()? != ROW_VERSION {
            return None;
        }
        let mut next = || {
            let value: f64 = parts.next()?.parse().ok()?;
            value.is_finite().then_some(value)
        };
        let (own, own_order) = (next()?, next()?);
        let mut row = [0.0; N];
        for value in &mut row {
            *value = next()?;
        }
        parts.next().is_none().then_some(Self {
            row,
            own,
            own_order,
        })
    }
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
    /// The person's own weights foresaw their picks better than the standard ones.
    pub own_weights: bool,
    /// Our order foresaw their picks next to a video better than YouTube's own order.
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
    passed_over: bool,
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
            .filter(|e| e.passed_over == passed)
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
    let weight = |e: &Example| {
        if e.passed_over {
            e.weight * scale
        } else {
            e.weight
        }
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

/// One card in a slate, scored by the ranking under test and by the one it has to beat.
#[derive(Clone, Copy, Debug)]
struct Scored {
    ours: f64,
    theirs: f64,
    picked: bool,
    enjoyed: bool,
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len() as f64
}

/// How often our score puts the `chosen` cards above those passed over (0.5 is a coin toss), and
/// how far that is ahead of the other ranking. `None`: nothing to compare.
fn placing(slate: &[Scored], chosen: fn(&Scored) -> bool) -> Option<(f64, f64)> {
    let (mut ours, mut theirs, mut pairs) = (0.0, 0.0, 0.0);
    let better = |a: f64, b: f64| if a == b { 0.5 } else { flag(a > b) };
    for good in slate.iter().filter(|c| chosen(c)) {
        for bad in slate.iter().filter(|c| !c.picked) {
            ours += better(good.ours, bad.ours);
            theirs += better(good.theirs, bad.theirs);
            pairs += 1.0;
        }
    }
    (pairs > 0.0).then(|| (ours / pairs, (ours - theirs) / pairs))
}

/// True when our ranking foresees what they pick clearly better than the other one. Cards are
/// only compared within one slate (newest slate first), so what the person never had to choose
/// between is never held against each other.
///
/// Every pick counts, enjoyed or not. Leaving out the ones they gave up on would let any
/// ranking that prefers short videos win: those get finished more often, however they were
/// picked. Being ahead on the enjoyed ones is only asked for on top.
fn beats(slates: impl Iterator<Item = Vec<Scored>>) -> bool {
    let mut places = Vec::new();
    let mut leads = Vec::new();
    let mut enjoyed_leads = Vec::new();
    for slate in slates {
        if let Some((place, lead)) = placing(&slate, |c| c.picked) {
            places.push(place);
            leads.push(lead);
        }
        if let Some((_, lead)) = placing(&slate, |c| c.enjoyed) {
            enjoyed_leads.push(lead);
        }
        if leads.len() == MAX_SLATES {
            break;
        }
    }
    let n = leads.len();
    if n < MIN_SLATES || enjoyed_leads.is_empty() {
        return false;
    }
    let lead = mean(&leads);
    let spread = leads.iter().map(|l| (l - lead).powi(2)).sum::<f64>();
    let error = (spread / (n * (n - 1)) as f64).sqrt();
    mean(&places) >= MIN_AUC
        && lead > 0.0
        && lead >= WIN_ERRORS * error
        && mean(&enjoyed_leads) > 0.0
}

/// Groups `offers` (oldest first) into slates: cards seen together in one place and judged by
/// the same taste.
fn slates(offers: &[Offer]) -> Vec<Vec<&Offer>> {
    let mut slates: Vec<Vec<&Offer>> = Vec::new();
    let mut open: HashMap<(&str, i64), usize> = HashMap::new();
    for offer in offers {
        let key = (offer.beside.as_str(), offer.taste);
        let same = open.get(&key).copied().filter(|at| {
            slates[*at]
                .last()
                .is_some_and(|o| offer.at - o.at <= SITTING_SECS)
        });
        match same {
            Some(at) => slates[at].push(offer),
            None => {
                open.insert(key, slates.len());
                slates.push(vec![offer]);
            }
        }
    }
    slates
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ranking {
    Standard,
    Own,
}

/// What has been proven so far, and by which ranking autoplay may pick.
fn judge(offers: &[Offer], examples: usize) -> (Report, Option<Ranking>) {
    let mut report = Report {
        examples,
        ..Report::default()
    };
    if examples < MIN_EXAMPLES {
        return (report, None);
    }
    let slates = slates(offers);
    let wins = |scores: &dyn Fn(&Prediction) -> (f64, f64), beside_only: bool| {
        let scored = |slate: &Vec<&Offer>| -> Vec<Scored> {
            slate
                .iter()
                .map(|offer| {
                    let (ours, theirs) = scores(&offer.prediction);
                    Scored {
                        ours,
                        theirs,
                        picked: offer.enjoyed.is_some(),
                        enjoyed: offer.enjoyed.is_some_and(|e| e >= 0.5),
                    }
                })
                .collect()
        };
        beats(
            slates
                .iter()
                .rev()
                .filter(|s| !beside_only || !s[0].beside.is_empty())
                .map(scored),
        )
    };
    let standard = |p: &Prediction| dot(&STANDARD_WEIGHTS, &p.row);
    let standard_order = |p: &Prediction| STANDARD_WEIGHTS[YOUTUBE] * p.row[YOUTUBE];
    // Without YouTube's order: someone who just takes the first card would otherwise prove
    // weights that then arrange a page where that order plays no part.
    report.own_weights = wins(&|p| (p.own, standard(p) - standard_order(p)), false);
    // Autoplay is another question, so whichever ranking it uses has to win this one itself.
    let next = if wins(&|p| (p.own + p.own_order, p.row[YOUTUBE]), true) {
        Some(Ranking::Own)
    } else if wins(&|p| (standard(p), p.row[YOUTUBE]), true) {
        Some(Ranking::Standard)
    } else {
        None
    };
    report.up_next = next.is_some();
    (report, next)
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
    /// The weights that may pick for autoplay, once some have beaten YouTube's order.
    next_weights: Option<Row>,
    pub report: Report,
    /// The person's own weights, whether or not they are in use.
    own: Row,
}

/// One step of the replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    /// Describe a video with what is known as they choose it.
    Choose,
    /// Take in how it went.
    Learn,
}

impl Taste {
    /// Learns from `events` (any order) and `offers` (oldest first). `subscriptions` maps
    /// channel id to when it was added.
    pub fn learn(
        mut events: Vec<Event>,
        offers: &[Offer],
        subscriptions: &HashMap<String, i64>,
        youtube: &YouTubeFacts,
        now: i64,
    ) -> Self {
        for event in &mut events {
            event.at = event.at.clamp(0, now.max(0));
            event.chosen_at = event.chosen_at.clamp(0, event.at);
            event.enjoyed = event.enjoyed.clamp(0.0, 1.0);
        }
        // Ids break ties, so the same history always gives the same result.
        events.sort_by(|a, b| a.facts.video_id.cmp(&b.facts.video_id));
        let is_choice = |e: &Event| !matches!(e.kind, EventKind::PassedOver | EventKind::Imported);
        let mut steps: Vec<(i64, usize, Step)> = Vec::with_capacity(events.len() * 2);
        for (i, event) in events.iter().enumerate() {
            if is_choice(event) && !event.offered {
                steps.push((event.chosen_at, i, Step::Choose));
            }
            steps.push((event.at, i, Step::Learn));
        }
        steps.sort_unstable();

        let mut state = State {
            now,
            ..State::default()
        };
        let mut examples: Vec<Example> = offers
            .iter()
            .map(|offer| Example {
                row: offer.prediction.row,
                enjoyed: offer.enjoyed.unwrap_or(0.0).clamp(0.0, 1.0),
                weight: offer.enjoyed.map_or(PASSED_OVER_WEIGHT, |_| 1.0),
                passed_over: offer.enjoyed.is_none(),
            })
            .collect();
        for (at, i, step) in steps {
            let event = &events[i];
            match step {
                Step::Choose => {
                    let subscribed = subscriptions
                        .get(&event.facts.channel_id)
                        .is_some_and(|since| *since <= at);
                    let mut row = state.features(&event.facts, subscribed, at);
                    // Only something on screen can be rejected.
                    row[OFFERED] = flag(event.kind == EventKind::Rejected);
                    examples.push(Example {
                        row,
                        enjoyed: event.enjoyed,
                        weight: event.weight,
                        passed_over: false,
                    });
                }
                Step::Learn => state.learn(event, youtube),
            }
        }
        let (report, next) = judge(offers, events.iter().filter(|e| is_choice(e)).count());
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
            next_weights: next.map(|ranking| match ranking {
                Ranking::Own => own,
                Ranking::Standard => STANDARD_WEIGHTS,
            }),
            report,
            own,
        }
    }

    /// When this was worked out: the latest moment it can know anything about.
    pub fn learned_at(&self) -> i64 {
        self.state.now
    }

    /// Notes what each ranking makes of a card now on screen. `youtube_rank` is its place in
    /// the related list it is shown in; `None` on a page of suggestions.
    pub fn predict(&self, facts: &VideoFacts, youtube_rank: Option<usize>) -> Prediction {
        let mut row = self.row(facts);
        if let Some(rank) = youtube_rank {
            row = beside_current(row, rank);
        }
        let own_order = self.own[YOUTUBE] * row[YOUTUBE];
        let own = dot(&self.own, &row) - own_order;
        // The same for every card in the slate, so it cannot change their order.
        row[OFFERED] = 1.0;
        Prediction {
            row,
            own,
            own_order,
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

    /// The best of `related` (each with its place in YouTube's order) to autoplay, or `None`
    /// while that order has not been beaten.
    pub fn up_next(&self, related: &[(usize, VideoFacts)]) -> Option<String> {
        let weights = self.next_weights?;
        related
            .iter()
            .map(|(rank, facts)| {
                let row = beside_current(self.row(facts), *rank);
                (dot(&weights, &row), &facts.video_id)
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
            offered: false,
        }
    }

    fn learn(events: Vec<Event>, related: &YouTubeFacts) -> Taste {
        Taste::learn(events, &[], &HashMap::new(), related, NOW)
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

    /// `count` related lists, a day apart, next to a video "s": a dull video in YouTube's first
    /// place and a fun one in second. They pick the second if `takes_fun`, otherwise the first.
    fn choices_beside(taste: &Taste, count: usize, takes_fun: bool) -> Vec<Offer> {
        let cards = [facts("f", "dull", ""), facts("g", "fun", "")];
        (0..count)
            .flat_map(|i| {
                let at = NOW - ((count - i) * 24) as i64 * HOUR;
                let offer = |(rank, f): (usize, &VideoFacts)| Offer {
                    at,
                    beside: "s".into(),
                    taste: taste.learned_at(),
                    prediction: taste.predict(f, Some(rank)),
                    enjoyed: ((rank == 1) == takes_fun).then_some(1.0),
                };
                cards.iter().enumerate().map(offer).collect::<Vec<_>>()
            })
            .collect()
    }

    /// `count` videos they watched long ago: enough to be judged on.
    fn earlier_choices(count: usize) -> Vec<Event> {
        (0..count)
            .map(|i| {
                let fun = i % 2 == 0;
                let channel = if fun { "fun" } else { "dull" };
                choice(facts(&format!("w{i}"), channel, ""), 3_000, flag(fun))
            })
            .collect()
    }

    fn learn_with(events: Vec<Event>, offers: &[Offer]) -> Taste {
        Taste::learn(
            events,
            offers,
            &HashMap::new(),
            &YouTubeFacts::default(),
            NOW,
        )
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
        // Nothing but YouTube's order tells the two videos apart.
        let nobody = learn(Vec::new(), &YouTubeFacts::default());
        let follows = learn_with(Vec::new(), &choices_beside(&nobody, 60, false));
        let ignores = learn_with(Vec::new(), &choices_beside(&nobody, 60, true));
        assert!(follows.own[YOUTUBE] > STANDARD_WEIGHTS[YOUTUBE]);
        assert!(ignores.own[YOUTUBE] < STANDARD_WEIGHTS[YOUTUBE]);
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
    fn own_weights_need_enough_choices_and_a_win() {
        let nobody = learn(Vec::new(), &YouTubeFacts::default());
        // Loves Shorts, which the standard weights mark down.
        let mut short = facts("a", "c1", "");
        short.kind = TubeVideoKind::Short;
        let long = facts("b", "c2", "");
        let mut fan = nobody;
        fan.own[SHORT] = 2.0;
        let offers: Vec<Offer> = (0..30)
            .flat_map(|i| {
                [&short, &long].map(|f| Offer {
                    at: NOW - (30 - i) * 24 * HOUR,
                    beside: String::new(),
                    taste: 1,
                    prediction: fan.predict(f, None),
                    enjoyed: (f == &short).then_some(1.0),
                })
            })
            .collect();
        let few = learn_with(earlier_choices(MIN_EXAMPLES - 1), &offers);
        assert!(!few.report.own_weights);
        assert_eq!(few.weights, STANDARD_WEIGHTS);
        let many = learn_with(earlier_choices(MIN_EXAMPLES), &offers);
        assert!(many.report.own_weights, "{:?}", many.report);
        assert!(many.score(&short) > many.score(&long));
        // The same choices, but nothing on record about foreseeing them.
        let unproven = learn_with(earlier_choices(MIN_EXAMPLES), &[]);
        assert_eq!(unproven.weights, STANDARD_WEIGHTS);
    }

    #[test]
    fn up_next_waits_until_it_beats_youtubes_order() {
        let next = [(0, facts("n1", "dull", "")), (1, facts("n2", "fun", ""))];
        let before = learn(earlier_choices(MIN_EXAMPLES), &YouTubeFacts::default());
        let choices = |n| choices_beside(&before, n, true);

        let early = learn_with(earlier_choices(MIN_EXAMPLES), &choices(MIN_SLATES - 1));
        assert!(!early.report.up_next);
        assert_eq!(early.up_next(&next), None);

        let later = learn_with(earlier_choices(MIN_EXAMPLES), &choices(MIN_SLATES));
        assert!(later.report.up_next, "{:?}", later.report);
        assert_eq!(later.up_next(&next).as_deref(), Some("n2"));
        assert_eq!(later.up_next(&[]), None);

        // Someone who takes YouTube's first suggestion is better served by YouTube.
        let follows = choices_beside(&before, 60, false);
        let content = learn_with(earlier_choices(MIN_EXAMPLES), &follows);
        assert!(!content.report.up_next);
    }

    #[test]
    fn a_slate_is_one_place_one_sitting_and_one_taste() {
        let nobody = learn(Vec::new(), &YouTubeFacts::default());
        let card = |at: i64, beside: &str, taste: i64| Offer {
            at,
            beside: beside.into(),
            taste,
            prediction: nobody.predict(&facts("x", "c", ""), None),
            enjoyed: None,
        };
        let offers = [
            card(0, "", 1),
            card(60, "", 1),
            card(70, "a", 1),
            card(80, "", 2),
            card(120, "", 1),
            card(120 + SITTING_SECS + 1, "", 1),
        ];
        let sizes: Vec<usize> = slates(&offers).iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![3, 1, 1, 1]);
    }

    /// Weeks of realistic use in which what they see follows from what was learned: a page of
    /// suggestions, then two related lists, now and then a search. Cards they pass over come
    /// back, the way they do on the real page.
    #[derive(Clone, Copy)]
    struct Viewer {
        days: usize,
        channels: usize,
        picks: Picks,
        /// Watches everything for about this many minutes. `None`: finishes what they like, or
        /// anything at a coin toss.
        minutes: Option<f64>,
    }

    #[derive(Clone, Copy)]
    enum Picks {
        /// Each card is this much less likely than the one before; `1.0`: any card.
        Blindly(f64),
        /// The first card they like, nine times out of ten.
        Liked(fn(&VideoFacts) -> bool),
    }

    /// One person's stay, as the server would store it.
    #[derive(Default)]
    struct Diary {
        watched: Vec<Event>,
        seen: HashSet<String>,
        /// Video id to how often it was passed over and when last.
        passed: HashMap<String, (u32, i64)>,
        offers: Vec<Offer>,
        youtube: YouTubeFacts,
    }

    impl Viewer {
        fn videos(&self, random: &mut Random) -> Vec<VideoFacts> {
            (0..self.channels * 12)
                .map(|i| {
                    let mut f = facts(&format!("v{i}"), &format!("c{}", i % self.channels), "");
                    // A channel mostly keeps to its own topics.
                    let topic = (i % self.channels + (random.next() % 3) as usize) % 12;
                    f.title = format!("topic{topic} item{}", random.next() % 40);
                    if random.unit() < 0.15 {
                        f.kind = TubeVideoKind::Short;
                    }
                    f.duration_secs = Some([120, 600, 900, 2_400][(random.next() % 4) as usize]);
                    f.views = Some(10u64.pow(3 + (random.next() % 4) as u32));
                    f.published_at = Some(NOW - (random.next() % 90) as i64 * 24 * HOUR);
                    f
                })
                .collect()
        }

        fn taste(&self, diary: &Diary, videos: &HashMap<String, VideoFacts>, now: i64) -> Taste {
            let mut events = diary.watched.clone();
            for (id, (times, at)) in &diary.passed {
                if !diary.seen.contains(id) {
                    let mut e = event(videos[id].clone(), *at, 0.0, EventKind::PassedOver);
                    e.weight = PASSED_OVER_WEIGHT * f64::from((*times).min(5));
                    events.push(e);
                }
            }
            Taste::learn(events, &diary.offers, &HashMap::new(), &diary.youtube, now)
        }

        /// The card they take from `cards`.
        fn choose(&self, random: &mut Random, cards: &[VideoFacts]) -> usize {
            match self.picks {
                Picks::Liked(likes) if random.unit() < 0.9 => {
                    cards.iter().position(likes).unwrap_or(0)
                }
                Picks::Blindly(next) if next < 1.0 => {
                    (0..cards.len()).find(|_| random.unit() > next).unwrap_or(0)
                }
                _ => (random.next() % cards.len() as u64) as usize,
            }
        }

        fn watch(&self, random: &mut Random, diary: &mut Diary, f: &VideoFacts, at: i64) -> f64 {
            let enjoyed = match (self.minutes, self.picks) {
                (Some(minutes), _) => {
                    let secs = minutes * 60.0 * (0.5 + random.unit());
                    let part = secs / f.duration_secs.unwrap() as f64;
                    (part / 0.7).max(secs / 1_500.0).min(1.0)
                }
                (None, Picks::Liked(likes)) => flag(likes(f) == (random.unit() < 0.9)),
                (None, Picks::Blindly(_)) => flag(random.unit() < 0.6),
            };
            let mut e = event(f.clone(), at + 600, enjoyed, EventKind::Watched);
            e.chosen_at = at;
            diary.watched.retain(|w| w.facts.video_id != f.video_id);
            diary.watched.push(e);
            diary.seen.insert(f.video_id.clone());
            enjoyed
        }

        /// Puts `cards` on screen, notes what `taste` makes of them, and lets them pick one.
        fn offer(
            &self,
            random: &mut Random,
            diary: &mut Diary,
            taste: &Taste,
            cards: &[VideoFacts],
            beside: &str,
            at: i64,
        ) -> VideoFacts {
            let picked = self.choose(random, cards);
            let notes: Vec<Prediction> = (0..cards.len())
                .map(|i| taste.predict(&cards[i], (!beside.is_empty()).then_some(i)))
                .collect();
            let enjoyed = self.watch(random, diary, &cards[picked], at + 20);
            diary.watched.last_mut().unwrap().offered = true;
            for (i, prediction) in notes.into_iter().enumerate() {
                if i != picked {
                    let passed = diary.passed.entry(cards[i].video_id.clone()).or_default();
                    *passed = (passed.0 + 1, at);
                }
                diary.offers.push(Offer {
                    at,
                    beside: beside.into(),
                    taste: taste.learned_at(),
                    prediction,
                    enjoyed: (i == picked).then_some(enjoyed),
                });
            }
            cards[picked].clone()
        }

        /// The reports of every day.
        fn live(&self, seed: u64) -> Vec<Report> {
            let random = &mut Random(seed);
            let videos = self.videos(random);
            let by_id: HashMap<String, VideoFacts> = videos
                .iter()
                .map(|f| (f.video_id.clone(), f.clone()))
                .collect();
            let mut diary = Diary::default();
            let mut reports = Vec::new();
            for day in 0..self.days {
                let mut t = NOW - (self.days - day) as i64 * 24 * HOUR;
                if day < 5 || random.unit() < 0.4 {
                    let found = &videos[(random.next() % videos.len() as u64) as usize];
                    self.watch(random, &mut diary, found, t - 2 * HOUR);
                }
                let taste = self.taste(&diary, &by_id, t);
                reports.push(taste.report);
                let pool: Vec<Candidate> = videos
                    .iter()
                    .filter(|f| !diary.seen.contains(&f.video_id))
                    .map(|f| Candidate {
                        facts: f.clone(),
                        passed_over: diary.passed.get(&f.video_id).map_or(0, |p| p.0),
                    })
                    .filter(|c| c.passed_over < 8)
                    .collect();
                let page: Vec<VideoFacts> = taste
                    .arrange(&pool, random.next(), 12)
                    .iter()
                    .map(|p| pool[p.index].facts.clone())
                    .collect();
                let mut current = self.offer(random, &mut diary, &taste, &page, "", t);
                for _ in 0..2 {
                    t += 640;
                    // The nearer the top, the likelier a channel on the same topics.
                    let place: usize = by_id[&current.video_id].channel_id[1..].parse().unwrap();
                    let mut list: Vec<VideoFacts> = Vec::new();
                    while list.len() < 20 {
                        let n = random.next() as usize % videos.len();
                        let near = random.unit() < 0.9 - 0.04 * list.len() as f64;
                        let n = if near {
                            (n - n % self.channels + place + n % 3) % videos.len()
                        } else {
                            n
                        };
                        if videos[n] != current && !list.contains(&videos[n]) {
                            list.push(videos[n].clone());
                        }
                    }
                    for f in &list {
                        let (id, channel) = (f.video_id.clone(), f.channel_id.clone());
                        diary.youtube.channels.insert(id, channel);
                    }
                    let ids = list.iter().map(|f| f.video_id.clone()).collect();
                    let beside = current.video_id.clone();
                    diary.youtube.related.insert(beside.clone(), ids);
                    current = self.offer(random, &mut diary, &taste, &list[..8], &beside, t);
                }
            }
            reports.push(self.taste(&diary, &by_id, NOW).report);
            reports
        }

        /// How many of `runs` people like this end up with their own weights, and how many
        /// with an autoplay pick.
        fn unlocked(&self, runs: u64) -> (usize, usize) {
            let last = |seed| *self.live(seed * 7_919 + 1).last().unwrap();
            let reports: Vec<Report> = (0..runs).map(last).collect();
            let count = |of: fn(&Report) -> bool| reports.iter().filter(|r| of(r)).count();
            (count(|r| r.own_weights), count(|r| r.up_next))
        }
    }

    #[test]
    fn choosing_blindly_unlocks_nothing() {
        // Any card, or mostly the first ones; finishing at a coin toss, or watching everything
        // for a while, which finishes short videos far more often.
        for (picks, minutes) in [(1.0, None), (1.0, Some(6.0)), (0.5, None), (0.5, Some(6.0))] {
            let viewer = Viewer {
                days: 60,
                channels: 100,
                picks: Picks::Blindly(picks),
                minutes,
            };
            assert_eq!(viewer.unlocked(2), (0, 0), "{picks} {minutes:?}");
        }
    }

    #[test]
    fn a_clear_taste_unlocks_what_it_should() {
        let viewer = |likes, days| Viewer {
            days,
            channels: 100,
            picks: Picks::Liked(likes),
            minutes: None,
        };
        // The opposite of the standard start, so only own weights can follow it.
        let shorts = viewer(|f| f.kind == TubeVideoKind::Short, 40);
        assert_eq!(shorts.unlocked(2), (2, 2));
        // The standard weights follow topics too, so the page can stay as it is, but next to a
        // video their own weights do clearly better than YouTube's order.
        let topics = viewer(
            |f| {
                ["topic3 ", "topic4 "]
                    .iter()
                    .any(|t| f.title.starts_with(t))
            },
            80,
        );
        assert_eq!(topics.unlocked(2).1, 2);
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
    fn a_win_has_to_be_clear() {
        let card = |ours, theirs, picked, enjoyed| Scored {
            ours,
            theirs,
            picked,
            enjoyed,
        };
        let slate = |ours| vec![card(ours, 0.0, true, true), card(0.5, 1.0, false, false)];
        assert!(!beats(std::iter::repeat_n(slate(1.0), MIN_SLATES - 1)));
        assert!(beats(std::iter::repeat_n(slate(1.0), MIN_SLATES)));
        assert!(!beats(std::iter::repeat_n(slate(0.0), 100)), "no better");
        // Slates without a choice in them say nothing.
        let lonely = vec![card(1.0, 0.0, true, true)];
        assert!(!beats(std::iter::repeat_n(lonely, 100)));
        // Foreseeing only what they then give up on is not worth following.
        let mut left = slate(1.0);
        left[0].enjoyed = false;
        assert!(!beats(std::iter::repeat_n(left.clone(), 100)));
        // But those picks count: here we foresee the others and miss these.
        left[0].ours = 0.0;
        left[0].theirs = 1.0;
        let mixed = (0..100).map(|i| if i % 2 == 0 { slate(1.0) } else { left.clone() });
        assert!(!beats(mixed));
        // Ahead slightly more often than not is luck.
        let close = |i: usize| {
            let (ours, theirs) = if i % 9 < 5 { (1.0, 0.0) } else { (0.0, 1.0) };
            vec![card(ours, theirs, true, true), card(0.5, 0.5, false, false)]
        };
        assert!(!beats((0..45).map(close)));
        // Only the latest count.
        let faded = std::iter::repeat_n(slate(0.0), MAX_SLATES);
        assert!(!beats(faded.chain(std::iter::repeat_n(slate(1.0), 1_000))));
    }

    #[test]
    fn predictions_survive_storage() {
        let taste = learn(earlier_choices(9), &YouTubeFacts::default());
        let mut f = facts("n", "fun", "Kelp");
        f.views = Some(123_456);
        let made = taste.predict(&f, Some(3));
        let read = Prediction::decode(&made.encode()).expect("decodes");
        assert!((made.own - read.own).abs() < 1e-3);
        assert!((made.own_order - read.own_order).abs() < 1e-3);
        assert!(made.own_order != 0.0);
        for (a, b) in made.row.iter().zip(&read.row) {
            assert!((a - b).abs() < 1e-3, "{a} {b}");
        }
        let encoded = made.encode();
        for bad in [
            "",
            "1",
            "0 1 2",
            &encoded.replacen('1', "99", 1),
            &format!("{encoded} 0"),
            &encoded.replacen(' ', " NaN ", 1),
        ] {
            assert_eq!(Prediction::decode(bad), None, "{bad}");
        }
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
