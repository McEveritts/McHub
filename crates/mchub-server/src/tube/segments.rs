//! Where the segments of a file are, read from the index at its start (`sidx` in MP4, `Cues` in
//! WebM). The player reads the same index to decide what to ask for, so whoever knows the map
//! knows the player's next request byte for byte.

/// More entries than any real index holds (a day of two-second segments).
const MAX_SEGMENTS: usize = 50_000;

const EBML_ID: u32 = 0x1A45_DFA3;
const SEGMENT_ID: u32 = 0x1853_8067;
const CUES_ID: u32 = 0x1C53_BB6B;
const CUE_POINT_ID: u32 = 0xBB;
const CUE_TIME_ID: u32 = 0xB3;
const CUE_POSITIONS_ID: u32 = 0xB7;
const CUE_CLUSTER_ID: u32 = 0xF1;

#[derive(Clone, Debug, PartialEq)]
pub struct SegmentMap {
    /// First byte of every segment, then the byte after the last one.
    offsets: Vec<u64>,
    /// Start of every segment in seconds.
    times: Vec<f64>,
    /// Length of the last one (a guess where the index does not say).
    last: f64,
}

impl SegmentMap {
    /// Reads the map from the first bytes of a file: `head` is `0..=index_end`, the index starts
    /// at `index_start` and the whole file has `len` bytes. `None`: not an index this understands.
    pub fn parse(head: &[u8], index_start: u64, len: u64) -> Option<Self> {
        let map = if u32::from_be_bytes(head.get(..4)?.try_into().ok()?) == EBML_ID {
            parse_cues(head, index_start, len)
        } else {
            parse_sidx(head, index_start)
        }?;
        let ordered = map.offsets.windows(2).all(|w| w[0] < w[1])
            && map.times.windows(2).all(|w| w[0] <= w[1]);
        let inside = *map.offsets.first()? >= head.len() as u64 && *map.offsets.last()? <= len;
        (ordered && inside).then_some(map)
    }

    pub fn len(&self) -> usize {
        self.times.len()
    }

    pub fn is_empty(&self) -> bool {
        self.times.is_empty()
    }

    /// Inclusive byte range of segment `index`.
    pub fn range(&self, index: usize) -> Option<(u64, u64)> {
        Some((*self.offsets.get(index)?, *self.offsets.get(index + 1)? - 1))
    }

    /// The segment whose first byte is `start`.
    pub fn starting_at(&self, start: u64) -> Option<usize> {
        self.offsets[..self.len()].binary_search(&start).ok()
    }

    /// The segment that plays at `secs`.
    pub fn at_time(&self, secs: f64) -> usize {
        self.times.partition_point(|t| *t <= secs).saturating_sub(1)
    }

    /// When segment `index` is over, in seconds.
    pub fn end_time(&self, index: usize) -> f64 {
        match (self.times.get(index + 1), self.times.last()) {
            (Some(next), _) => *next,
            (None, Some(last)) => last + self.last,
            (None, None) => 0.0,
        }
    }

    /// Seconds segment `index` plays for.
    pub fn duration(&self, index: usize) -> f64 {
        self.end_time(index) - self.times.get(index).copied().unwrap_or(0.0)
    }
}

fn be(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |n, b| n << 8 | u64::from(*b))
}

fn parse_sidx(head: &[u8], index_start: u64) -> Option<SegmentMap> {
    let mut at = usize::try_from(index_start).ok()?;
    let (body, end) = loop {
        let rest = head.get(at..)?;
        let size = usize::try_from(be(rest.get(..4)?)).ok()?;
        let whole = rest.get(..size).filter(|_| size >= 8)?;
        at += size;
        if whole[4..8] == *b"sidx" {
            break (&whole[8..], at as u64);
        }
    };
    let wide = *body.first()? != 0;
    let timescale = be(body.get(8..12)?) as f64;
    if timescale <= 0.0 {
        return None;
    }
    let (time, first, refs) = if wide {
        (
            be(body.get(12..20)?),
            be(body.get(20..28)?),
            body.get(28..)?,
        )
    } else {
        (
            be(body.get(12..16)?),
            be(body.get(16..20)?),
            body.get(20..)?,
        )
    };
    let count = usize::try_from(be(refs.get(2..4)?)).ok()?;
    let mut offset = end.checked_add(first)?;
    let mut time = time;
    let mut last = 0.0;
    let mut offsets = Vec::with_capacity(count + 1);
    let mut times = Vec::with_capacity(count);
    offsets.push(offset);
    for entry in refs.get(4..4 + count * 12)?.as_chunks::<12>().0 {
        let size = be(&entry[..4]);
        // The top bit marks a reference to another index.
        if size & 0x8000_0000 != 0 {
            return None;
        }
        times.push(time as f64 / timescale);
        let ticks = be(&entry[4..8]);
        last = ticks as f64 / timescale;
        time = time.checked_add(ticks)?;
        offset = offset.checked_add(size)?;
        offsets.push(offset);
    }
    (count > 0).then_some(SegmentMap {
        offsets,
        times,
        last,
    })
}

/// One EBML element: id, payload and what follows it. A payload longer than `data` (the segment
/// that holds the whole file) is cut at its end.
fn element(data: &[u8]) -> Option<(u32, &[u8], &[u8])> {
    let id_len = data.first()?.leading_zeros() as usize + 1;
    if id_len > 4 {
        return None;
    }
    let id = u32::try_from(be(data.get(..id_len)?)).ok()?;
    let rest = &data[id_len..];
    let size_len = rest.first()?.leading_zeros() as usize + 1;
    if size_len > 8 {
        return None;
    }
    let size = be(rest.get(..size_len)?) & ((1u64 << (7 * size_len)) - 1);
    let payload = &rest[size_len..];
    let cut = usize::try_from(size)
        .unwrap_or(usize::MAX)
        .min(payload.len());
    Some((id, &payload[..cut], &payload[cut..]))
}

fn child(mut data: &[u8], wanted: u32) -> Option<&[u8]> {
    while !data.is_empty() {
        let (id, payload, rest) = element(data)?;
        if id == wanted {
            return Some(payload);
        }
        data = rest;
    }
    None
}

/// Cue times count in milliseconds: YouTube never sets another `TimecodeScale`.
fn parse_cues(head: &[u8], index_start: u64, len: u64) -> Option<SegmentMap> {
    let (_, _, after_header) = element(head)?;
    let (id, body, _) = element(after_header)?;
    if id != SEGMENT_ID {
        return None;
    }
    // Cluster positions count from the first byte inside the segment.
    let base = (body.as_ptr() as usize - head.as_ptr() as usize) as u64;
    let (id, mut points, _) = element(head.get(usize::try_from(index_start).ok()?..)?)?;
    if id != CUES_ID {
        return None;
    }
    let mut offsets = Vec::new();
    let mut times = Vec::new();
    while !points.is_empty() && times.len() < MAX_SEGMENTS {
        let (id, point, rest) = element(points)?;
        points = rest;
        if id != CUE_POINT_ID {
            continue;
        }
        let cluster = child(child(point, CUE_POSITIONS_ID)?, CUE_CLUSTER_ID)?;
        offsets.push(base.checked_add(be(cluster))?);
        times.push(be(child(point, CUE_TIME_ID)?) as f64 / 1000.0);
    }
    offsets.push(len);
    // Cues only say when a segment starts: take the last one to be as long as the one before.
    let last = match times[..] {
        [] => return None,
        [_] => 0.0,
        [.., before, last] => last - before,
    };
    Some(SegmentMap {
        offsets,
        times,
        last,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// `init_len` bytes of initialisation data and a `sidx` for segments of `(bytes, millis)`.
    pub(in crate::tube) fn mp4_head(init_len: usize, segments: &[(u32, u32)]) -> Vec<u8> {
        let mut sidx = vec![0u8; 4];
        sidx.extend_from_slice(&1u32.to_be_bytes());
        sidx.extend_from_slice(&1000u32.to_be_bytes());
        sidx.extend_from_slice(&[0; 8]);
        sidx.extend_from_slice(&(segments.len() as u32).to_be_bytes());
        for (bytes, millis) in segments {
            sidx.extend_from_slice(&bytes.to_be_bytes());
            sidx.extend_from_slice(&millis.to_be_bytes());
            sidx.extend_from_slice(&0x9000_0000u32.to_be_bytes());
        }
        let mut head = vec![0u8; init_len];
        head.extend_from_slice(&(sidx.len() as u32 + 8).to_be_bytes());
        head.extend_from_slice(b"sidx");
        head.extend_from_slice(&sidx);
        head
    }

    fn ebml(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&(payload.len() as u32 | 0x1000_0000).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn reads_an_mp4_index() {
        let head = mp4_head(700, &[(1_000, 5_000), (2_000, 4_000), (500, 1_500)]);
        let first = head.len() as u64;
        let map = SegmentMap::parse(&head, 700, first + 3_500).expect("map");
        assert_eq!(map.len(), 3);
        assert_eq!(map.range(0), Some((first, first + 999)));
        assert_eq!(map.range(2), Some((first + 3_000, first + 3_499)));
        assert_eq!(map.range(3), None);
        assert_eq!(map.starting_at(first + 1_000), Some(1));
        assert_eq!(map.starting_at(first + 1_001), None);
        assert_eq!(map.starting_at(first + 3_500), None, "end of the file");
        assert_eq!((map.end_time(0), map.duration(1)), (5.0, 4.0));
        assert_eq!((map.end_time(2), map.duration(2)), (10.5, 1.5));
        for (secs, index) in [(0.0, 0), (4.99, 0), (5.0, 1), (9.2, 2), (99.0, 2)] {
            assert_eq!(map.at_time(secs), index, "{secs}");
        }
    }

    #[test]
    fn reads_a_webm_index() {
        let header = ebml(&[0x1A, 0x45, 0xDF, 0xA3], &[0; 20]);
        let cue = |millis: u16, cluster: u32| {
            let positions = [ebml(&[0xF7], &[1]), ebml(&[0xF1], &cluster.to_be_bytes())].concat();
            let point = [
                ebml(&[0xB3], &millis.to_be_bytes()),
                ebml(&[0xB7], &positions),
            ]
            .concat();
            ebml(&[0xBB], &point)
        };
        // The segment claims the whole file, far more than the head holds.
        let mut head = header.clone();
        head.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0x01, 0, 0, 0, 0, 0x98, 0x96, 0x80]);
        let base = head.len() as u64;
        head.extend_from_slice(&ebml(&[0x15, 0x49, 0xA9, 0x66], &[0; 30]));
        let index_start = head.len() as u64;
        let cues = [cue(0, 4_000), cue(5_005, 9_000), cue(10_010, 12_345)].concat();
        head.extend_from_slice(&ebml(&[0x1C, 0x53, 0xBB, 0x6B], &cues));

        let map = SegmentMap::parse(&head, index_start, 20_000).expect("map");
        assert_eq!(map.len(), 3);
        assert_eq!(map.range(0), Some((base + 4_000, base + 8_999)));
        assert_eq!(map.range(2), Some((base + 12_345, 19_999)));
        assert_eq!(map.at_time(5.1), 1);
        assert_eq!(map.duration(0), 5.005);
        assert_eq!(map.end_time(2), 10.010 + 5.005);
    }

    #[test]
    fn refuses_what_it_does_not_understand() {
        let good = mp4_head(700, &[(1_000, 5_000), (2_000, 4_000)]);
        let len = good.len() as u64 + 3_000;
        assert!(SegmentMap::parse(&good, 700, len).is_some());
        assert!(
            SegmentMap::parse(&good, 700, len - 1).is_none(),
            "beyond the file"
        );
        assert!(SegmentMap::parse(&good, 0, len).is_none(), "no index there");
        assert!(SegmentMap::parse(&good, u64::MAX, len).is_none());
        assert!(SegmentMap::parse(&[], 0, len).is_none());
        assert!(SegmentMap::parse(&mp4_head(700, &[]), 700, len).is_none());
        let nested = mp4_head(700, &[(0x8000_0010, 5_000)]);
        assert!(SegmentMap::parse(&nested, 700, u64::MAX).is_none());
        let empty = mp4_head(700, &[(0, 5_000), (10, 5_000)]);
        assert!(
            SegmentMap::parse(&empty, 700, len).is_none(),
            "an empty segment"
        );
        // Every truncation is an error, never a panic.
        for cut in 0..good.len() {
            assert!(SegmentMap::parse(&good[..cut], 700, len).is_none(), "{cut}");
        }
        let webm = [
            &[0x1A, 0x45, 0xDF, 0xA3, 0x81, 0][..],
            &[0x18, 0x53, 0x80, 0x67, 0xFF],
        ]
        .concat();
        for start in 0..12 {
            assert!(SegmentMap::parse(&webm, start, len).is_none());
        }
    }
}
