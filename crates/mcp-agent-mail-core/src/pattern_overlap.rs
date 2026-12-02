use globset::{GlobBuilder, GlobMatcher};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    sync::Arc,
};

const PATTERN_CACHE_CAPACITY: usize = 4096;
// This cache is per worker thread. An entry limit alone can retain megabytes
// of caller-controlled path text per entry, multiplied by every live worker.
const PATTERN_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;
const PATTERN_CACHE_MAX_KEY_BYTES: usize = 4096;
const PATTERN_CACHE_MAX_MATCHERS: usize = 2048;

thread_local! {
    static PATTERN_CACHE: RefCell<PatternCache> = RefCell::new(PatternCache::new(
        PATTERN_CACHE_CAPACITY,
        PATTERN_CACHE_MAX_BYTES,
        PATTERN_CACHE_MAX_MATCHERS,
    ));
}

#[derive(Debug)]
struct PatternCacheEntry {
    compiled: Arc<CompiledPattern>,
    retained_bytes: usize,
    matchers: usize,
}

#[derive(Debug)]
struct PatternCache {
    capacity: usize,
    max_bytes: usize,
    max_matchers: usize,
    retained_bytes: usize,
    retained_matchers: usize,
    entries: HashMap<String, PatternCacheEntry>,
    order: VecDeque<String>,
}

impl PatternCache {
    fn new(capacity: usize, max_bytes: usize, max_matchers: usize) -> Self {
        Self {
            capacity,
            max_bytes,
            max_matchers,
            retained_bytes: 0,
            retained_matchers: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get_or_insert(&mut self, raw: &str) -> Arc<CompiledPattern> {
        if let Some(entry) = self.entries.get(raw) {
            let compiled = Arc::clone(&entry.compiled);
            // Move to back of order queue (LRU)
            if let Some(pos) = self.order.iter().position(|x| x == raw) {
                let val = self.order.remove(pos).unwrap();
                self.order.push_back(val);
            }
            return compiled;
        }

        let compiled = Arc::new(CompiledPattern::new(raw));
        // Optional memoization must never change which patterns are accepted,
        // and an uncacheable request must not evict useful small patterns.
        if self.capacity == 0 || raw.len() > PATTERN_CACHE_MAX_KEY_BYTES {
            return compiled;
        }
        let (retained_bytes, matchers) = compiled.cache_cost(raw.len());
        if retained_bytes > self.max_bytes || matchers > self.max_matchers {
            return compiled;
        }

        while self.entries.len() >= self.capacity
            || retained_bytes > self.max_bytes.saturating_sub(self.retained_bytes)
            || matchers > self.max_matchers.saturating_sub(self.retained_matchers)
        {
            let Some(oldest) = self.order.pop_front() else {
                return compiled;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.retained_bytes -= evicted.retained_bytes;
                self.retained_matchers -= evicted.matchers;
            }
        }

        let key = raw.to_owned();
        self.entries.insert(
            key.clone(),
            PatternCacheEntry {
                compiled: Arc::clone(&compiled),
                retained_bytes,
                matchers,
            },
        );
        self.order.push_back(key);
        self.retained_bytes += retained_bytes;
        self.retained_matchers += matchers;
        compiled
    }
}

fn normalize_pattern(pattern: &str) -> String {
    let trimmed = pattern.trim();
    let mut parts: Vec<&str> = Vec::with_capacity(trimmed.len() / 4 + 1);
    for component in trimmed.split(['/', '\\']) {
        match component {
            "" | "." => {}
            ".." => {
                if !parts.is_empty() {
                    parts.pop();
                }
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// Index a normalized path or literal prefix under the same case policy used
/// by overlap checks. Candidate routing must not discard case aliases before
/// the matcher can check them on macOS or Windows.
#[must_use]
pub fn routing_key(normalized: &str) -> String {
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        normalized.to_ascii_lowercase()
    } else {
        normalized.to_string()
    }
}

#[derive(Debug, Clone)]
pub struct CompiledPattern {
    norm: String,
    matcher: Option<GlobMatcher>,
    is_glob: bool,
    first_literal_segment_end: Option<usize>,
    segments: Vec<PatternSegment>,
    segments_are_complete: bool,
}

#[derive(Debug, Clone)]
pub enum PatternSegment {
    Literal(String),
    Glob { raw: String, matcher: GlobMatcher },
    Recursive, // "**"
}

impl PatternSegment {
    fn _matches_literal(&self, literal: &str) -> bool {
        match self {
            Self::Literal(l) => {
                if cfg!(any(target_os = "macos", target_os = "windows")) {
                    l.eq_ignore_ascii_case(literal)
                } else {
                    l == literal
                }
            }
            Self::Glob { matcher, .. } => matcher.is_match(literal),
            Self::Recursive => true,
        }
    }

    fn overlaps(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Literal(l1), Self::Literal(l2)) => {
                if cfg!(any(target_os = "macos", target_os = "windows")) {
                    l1.eq_ignore_ascii_case(l2)
                } else {
                    l1 == l2
                }
            }
            (Self::Glob { matcher, .. }, Self::Literal(l))
            | (Self::Literal(l), Self::Glob { matcher, .. }) => matcher.is_match(l),
            (
                Self::Glob {
                    raw: left_raw,
                    matcher: _,
                },
                Self::Glob {
                    raw: right_raw,
                    matcher: _,
                },
            ) => simple_glob_patterns_overlap(left_raw, right_raw).unwrap_or(true),
            (Self::Recursive, _) | (_, Self::Recursive) => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimpleGlobToken {
    Literal(char),
    AnyChar,
    AnyString,
}

const fn fold_ascii_case(ch: char) -> char {
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        ch.to_ascii_lowercase()
    } else {
        ch
    }
}

fn parse_simple_glob_tokens(segment: &str) -> Option<Vec<SimpleGlobToken>> {
    let mut tokens = Vec::with_capacity(segment.len());
    for ch in segment.chars() {
        match ch {
            '*' => {
                if tokens.last() != Some(&SimpleGlobToken::AnyString) {
                    tokens.push(SimpleGlobToken::AnyString);
                }
            }
            '?' => tokens.push(SimpleGlobToken::AnyChar),
            '[' | ']' | '{' | '}' => return None,
            other => tokens.push(SimpleGlobToken::Literal(fold_ascii_case(other))),
        }
    }
    Some(tokens)
}

/// Intersect sequences whose repeat token accepts zero or more arbitrary items.
/// `compatible` must be symmetric and is used only for two non-repeat items.
/// Both character globs (`*`) and path segments (`**`) have this recurrence.
///
/// Keep one suffix-DP row, not a matrix or a recursive call per input item.
/// Auxiliary space is O(min(n, m)); worst-case DP work remains O(n*m).
/// Mandatory anchored items are consumed first, keeping fixed-width inputs and
/// anchored mismatches linear even when the original inputs are very long.
fn sequence_patterns_overlap<T>(
    mut left: &[T],
    mut right: &[T],
    is_repeat: impl Fn(&T) -> bool,
    compatible: impl Fn(&T, &T) -> bool,
) -> bool {
    while let (Some((a, rest_a)), Some((b, rest_b))) = (left.split_first(), right.split_first()) {
        if is_repeat(a) || is_repeat(b) {
            break;
        }
        if !compatible(a, b) {
            return false;
        }
        left = rest_a;
        right = rest_b;
    }
    while let (Some((a, rest_a)), Some((b, rest_b))) = (left.split_last(), right.split_last()) {
        if is_repeat(a) || is_repeat(b) {
            break;
        }
        if !compatible(a, b) {
            return false;
        }
        left = rest_a;
        right = rest_b;
    }
    if left.is_empty() {
        return right.iter().all(&is_repeat);
    }
    if right.is_empty() {
        return left.iter().all(&is_repeat);
    }
    if left.iter().all(&is_repeat) || right.iter().all(&is_repeat) {
        return true;
    }

    // Intersection is symmetric. Put the shorter residual sequence in the
    // retained row; a deep path against a tiny recursive glob needs tiny space.
    let (rows, columns) = if left.len() >= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    let end = columns.len();
    let mut row = vec![false; end + 1];
    row[end] = true;
    for (j, item) in columns.iter().enumerate().rev() {
        row[j] = is_repeat(item) && row[j + 1];
    }
    for a in rows.iter().rev() {
        let repeats = is_repeat(a);
        let mut diagonal = row[end];
        row[end] = repeats && diagonal;
        for (j, b) in columns.iter().enumerate().rev() {
            let below = row[j];
            // A repeat can be empty or absorb the other sequence's next item.
            // Otherwise both items must match and both suffixes must overlap.
            row[j] = if repeats || is_repeat(b) {
                below || row[j + 1]
            } else {
                diagonal && compatible(a, b)
            };
            diagonal = below;
        }
    }
    row[0]
}

fn simple_glob_tokens_overlap(left: &[SimpleGlobToken], right: &[SimpleGlobToken]) -> bool {
    sequence_patterns_overlap(
        left,
        right,
        |token| *token == SimpleGlobToken::AnyString,
        |a, b| match (a, b) {
            (SimpleGlobToken::Literal(a), SimpleGlobToken::Literal(b)) => a == b,
            _ => true,
        },
    )
}

fn simple_glob_patterns_overlap(left: &str, right: &str) -> Option<bool> {
    let left_tokens = parse_simple_glob_tokens(left)?;
    let right_tokens = parse_simple_glob_tokens(right)?;
    Some(simple_glob_tokens_overlap(&left_tokens, &right_tokens))
}

/// Returns `true` if the string contains glob metacharacters (`*`, `?`, `[`, `{`).
#[must_use]
pub fn has_glob_meta(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'*' | b'?' | b'[' | b'{'))
}

fn first_literal_segment_end(norm: &str) -> Option<usize> {
    let seg_end = norm.find('/').unwrap_or(norm.len());
    let seg = &norm[..seg_end];
    if seg.is_empty() || has_glob_meta(seg) {
        None
    } else {
        Some(seg_end)
    }
}

fn is_directory_prefix(prefix: &str, full: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    // An unrelated Unicode path can have a scalar straddling prefix.len().
    // Compare bytes instead of slicing that path at a non-character boundary.
    let Some(head) = full.as_bytes().get(..prefix.len()) else {
        return false;
    };
    let is_prefix = if cfg!(any(target_os = "macos", target_os = "windows")) {
        head.eq_ignore_ascii_case(prefix.as_bytes())
    } else {
        head == prefix.as_bytes()
    };
    is_prefix
        && full
            .as_bytes()
            .get(prefix.len())
            .is_some_and(|b| *b == b'/')
}

impl CompiledPattern {
    /// Estimated retained cache bytes, including both raw keys and owned
    /// normalized/segment buffers. Globset does not expose its automaton heap
    /// size, so charge a 1 KiB base plus 32 bytes per regex byte for compiled
    /// state, in addition to its source and regex text. This is a weighting
    /// estimate, not an automaton heap bound or an RSS meter. The raw-key and
    /// matcher-count limits independently bound input and opaque object counts.
    fn cache_cost(&self, raw_bytes: usize) -> (usize, usize) {
        let mut bytes = std::mem::size_of::<Self>()
            .saturating_add(std::mem::size_of::<PatternCacheEntry>())
            .saturating_add(2 * std::mem::size_of::<String>())
            .saturating_add(2 * std::mem::size_of::<usize>())
            .saturating_add(raw_bytes.saturating_mul(2))
            .saturating_add(self.norm.capacity())
            .saturating_add(
                self.segments
                    .capacity()
                    .saturating_mul(std::mem::size_of::<PatternSegment>()),
            );
        let mut matchers = 0usize;
        let mut add_matcher = |matcher: &GlobMatcher| {
            matchers = matchers.saturating_add(1);
            let glob = matcher.glob();
            bytes = bytes
                .saturating_add(1024)
                .saturating_add(glob.glob().len().saturating_mul(2))
                .saturating_add(glob.regex().len().saturating_mul(33));
        };
        if let Some(matcher) = &self.matcher {
            add_matcher(matcher);
        }
        for segment in &self.segments {
            if let PatternSegment::Glob { matcher, .. } = segment {
                add_matcher(matcher);
            }
        }
        for segment in &self.segments {
            let owned = match segment {
                PatternSegment::Literal(value) | PatternSegment::Glob { raw: value, .. } => {
                    value.capacity()
                }
                PatternSegment::Recursive => 0,
            };
            bytes = bytes.saturating_add(owned);
        }
        (bytes, matchers)
    }

    #[must_use]
    pub fn new(raw: &str) -> Self {
        let norm = normalize_pattern(raw);
        let is_glob = has_glob_meta(&norm);
        let first_literal_segment_end = first_literal_segment_end(&norm);
        // On case-insensitive filesystems (macOS HFS+/APFS, Windows NTFS),
        // glob matching must be case-insensitive to correctly detect conflicts
        // between e.g. src/Main.rs and src/main.rs.
        let case_insensitive = cfg!(any(target_os = "macos", target_os = "windows"));

        let matcher = if is_glob {
            GlobBuilder::new(&norm)
                .literal_separator(true)
                .case_insensitive(case_insensitive)
                .build()
                .ok()
                .map(|g| g.compile_matcher())
        } else {
            None
        };

        let mut segments_are_complete = true;
        let segments = norm
            .split('/')
            .map(|s| {
                if s == "**" {
                    PatternSegment::Recursive
                } else if has_glob_meta(s) {
                    let m = GlobBuilder::new(s)
                        .literal_separator(true)
                        .case_insensitive(case_insensitive)
                        .build()
                        .ok()
                        .map(|g| g.compile_matcher());
                    m.map_or_else(
                        || {
                            // A valid whole glob can contain a slash inside
                            // alternation or a character class. Its fragments
                            // are not independent path-segment patterns.
                            segments_are_complete = false;
                            PatternSegment::Literal(s.to_string())
                        },
                        |matcher| PatternSegment::Glob {
                            raw: s.to_string(),
                            matcher,
                        },
                    )
                } else {
                    PatternSegment::Literal(s.to_string())
                }
            })
            .collect();

        Self {
            norm,
            matcher,
            is_glob,
            first_literal_segment_end,
            segments,
            segments_are_complete,
        }
    }

    /// Get a compiled pattern from the bounded thread-local cache, or compile
    /// it if missing. Oversized patterns still work but are not retained.
    #[must_use]
    pub fn cached(raw: &str) -> Arc<Self> {
        PATTERN_CACHE.with(|cache| cache.borrow_mut().get_or_insert(raw))
    }

    /// Returns the normalized pattern string.
    #[must_use]
    pub fn normalized(&self) -> &str {
        &self.norm
    }

    /// Returns `true` if the normalized pattern contains glob metacharacters.
    #[must_use]
    pub const fn is_glob(&self) -> bool {
        self.is_glob
    }

    /// Returns `true` when this pattern can participate in literal/glob matching.
    ///
    /// Exact paths are always matchable. Glob patterns are only matchable when
    /// the glob compiled successfully.
    #[must_use]
    pub const fn is_matchable(&self) -> bool {
        !self.is_glob || self.matcher.is_some()
    }

    /// Returns the first literal segment if it doesn't contain glob chars.
    ///
    /// E.g. `"src/api/*.rs"` → `Some("src")`, `"*.rs"` → `None`.
    #[must_use]
    pub fn first_literal_segment(&self) -> Option<&str> {
        self.first_literal_segment_end.map(|end| &self.norm[..end])
    }

    /// Returns `true` if the glob matcher matches the given path string.
    ///
    /// Returns `false` if the pattern couldn't be compiled.
    #[must_use]
    pub fn matches(&self, path: &str) -> bool {
        self.matcher.as_ref().is_some_and(|m| m.is_match(path))
            || (!self.is_glob && self.norm == path)
    }

    /// Returns the pre-compiled segments of this pattern.
    #[must_use]
    pub fn segments(&self) -> &[PatternSegment] {
        &self.segments
    }

    /// Prove shared scope without relying on conservative conflict fallbacks.
    ///
    /// Both patterns must be valid. Identical patterns, literal ancestry and
    /// concrete literal/glob matches are evidence; distinct glob/glob pairs
    /// are deliberately unproven. This may refuse a real intersection when
    /// the available representation cannot establish it, which is appropriate
    /// for authorization but not for ruling out reservation conflicts.
    #[must_use]
    pub fn proves_overlap(&self, other: &Self) -> bool {
        if !self.is_matchable() || !other.is_matchable() {
            return false;
        }
        if self.norm == other.norm {
            return true;
        }
        if self.is_glob && other.is_glob {
            return false;
        }
        if self.segments_are_complete && other.segments_are_complete {
            return self.overlaps(other);
        }

        // A full matcher can prove a cross-segment glob contains a concrete
        // path, as can a literal directory above its fixed textual prefix.
        // A conservative segment-decomposition fallback cannot.
        if self.is_glob {
            self.matches(&other.norm) || is_directory_prefix(&other.norm, &self.norm)
        } else {
            other.matches(&self.norm) || is_directory_prefix(&self.norm, &other.norm)
        }
    }

    /// Select existing reservation scope using the supported segment grammar.
    ///
    /// Unlike conflict detection, a filter must not expand its authority just
    /// because a valid whole glob could not be decomposed. Direct whole-glob
    /// matches, equality, ancestry and the existing segment overlap semantics
    /// remain supported; incomplete decompositions alone never select a lease.
    /// Use [`Self::proves_overlap`] for authorization, which also refuses
    /// ambiguous pairs of otherwise supported globs.
    #[must_use]
    pub fn overlaps_for_selection(&self, other: &Self) -> bool {
        self.overlaps_with_incomplete_fallback(other, false)
    }

    /// Conservatively detect possible reservation conflicts. An uncertain
    /// cross-segment glob intersection remains a potential conflict; it is not
    /// evidence for authorization or a broader release/renewal filter.
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        self.overlaps_with_incomplete_fallback(other, true)
    }

    fn overlaps_with_incomplete_fallback(
        &self,
        other: &Self,
        conservative_incomplete: bool,
    ) -> bool {
        let exact_match = if cfg!(any(target_os = "macos", target_os = "windows")) {
            self.norm.eq_ignore_ascii_case(&other.norm)
        } else {
            self.norm == other.norm
        };
        if exact_match {
            return true;
        }

        if !self.is_glob && is_directory_prefix(&self.norm, &other.norm) {
            return true;
        }

        if !other.is_glob && is_directory_prefix(&other.norm, &self.norm) {
            return true;
        }

        // 1. Check subset/containment (existing logic)
        // If one pattern matches the other's *string representation*, they definitely overlap.
        // This handles cases like `src/*.rs` matching `src/main.rs`.
        if let Some(a) = &self.matcher
            && (!other.is_glob || other.matcher.is_some())
            && a.is_match(&other.norm)
        {
            return true;
        }
        if let Some(b) = &other.matcher
            && (!self.is_glob || self.matcher.is_some())
            && b.is_match(&self.norm)
        {
            return true;
        }

        // Invalid glob patterns (failed compile) do not match anything.
        if (self.is_glob && self.matcher.is_none()) || (other.is_glob && other.matcher.is_none()) {
            return false;
        }

        // If both patterns start with different literal first segments, they are disjoint.
        if let (Some(left_end), Some(right_end)) = (
            self.first_literal_segment_end,
            other.first_literal_segment_end,
        ) {
            let left_seg = &self.norm[..left_end];
            let right_seg = &other.norm[..right_end];
            let mismatch = if cfg!(any(target_os = "macos", target_os = "windows")) {
                !left_seg.eq_ignore_ascii_case(right_seg)
            } else {
                left_seg != right_seg
            };
            if mismatch {
                return false;
            }
        }

        // Splitting `{src/lib,tests}/foo.rs` on `/` produces invalid glob
        // fragments. Treating those fragments as literals would miss its
        // intersection with `src/**`, even though both match src/lib/foo.rs.
        // Full-glob validity and disjoint literal prefixes were checked above;
        // when the segment representation is incomplete, retain a potential
        // conflict without expanding a possibly exponential set of alternates.
        if !self.segments_are_complete || !other.segments_are_complete {
            return conservative_incomplete;
        }

        // 2. Heuristic check for intersecting paths/globs
        // If they don't strictly match as strings, they might still intersect
        // (e.g., intersecting globs, or directory prefix containing a file).
        segments_overlap(&self.segments, &other.segments)
    }
}

/// Heuristic check for overlap between two glob patterns.
///
/// This precisely handles `*`/`?` segment globs and still respects path depth:
/// `*` only covers a single segment, while `**` can absorb arbitrary depth
/// mismatches. More complex segment syntax like classes/alternation remains
/// conservative.
fn segments_overlap(s1: &[PatternSegment], s2: &[PatternSegment]) -> bool {
    sequence_patterns_overlap(
        s1,
        s2,
        |segment| matches!(segment, PatternSegment::Recursive),
        PatternSegment::overlaps,
    )
}

/// Returns true when two glob/literal patterns overlap under Agent Mail semantics.
#[must_use]
pub fn patterns_overlap(left: &str, right: &str) -> bool {
    PATTERN_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let left = cache.get_or_insert(left);
        let right = cache.get_or_insert(right);
        left.overlaps(&right)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlaps_is_symmetric_for_equal_norms() {
        let a = CompiledPattern::new("./src/**");
        let b = CompiledPattern::new("src/**");
        assert!(a.overlaps(&b));
        assert!(b.overlaps(&a));
    }

    #[test]
    fn overlaps_falls_back_to_equality_if_any_glob_invalid() {
        // Glob with an unclosed character class should fail to compile.
        // In that case we must not attempt matching: only equality counts.
        let invalid = CompiledPattern::new("[abc");
        let other = CompiledPattern::new("abc");
        assert!(!invalid.overlaps(&other));
        assert!(!other.overlaps(&invalid));

        let invalid_same = CompiledPattern::new(" [abc ");
        assert!(invalid.overlaps(&invalid_same));

        let invalid_other = CompiledPattern::new("[def");
        assert!(!invalid.overlaps(&invalid_other));
    }

    // ── normalize_pattern tests ──────────────────────────────────────

    #[test]
    fn normalize_strips_dot_slash_prefix() {
        assert_eq!(normalize_pattern("./src/main.rs"), "src/main.rs");
        assert_eq!(normalize_pattern("././src/main.rs"), "src/main.rs");
        assert_eq!(normalize_pattern("./"), "");
    }

    #[test]
    fn normalize_converts_backslashes() {
        assert_eq!(normalize_pattern("src\\lib.rs"), "src/lib.rs");
        assert_eq!(normalize_pattern("a\\b\\c"), "a/b/c");
    }

    #[test]
    fn normalize_strips_leading_slash() {
        assert_eq!(normalize_pattern("/src/main.rs"), "src/main.rs");
    }

    #[test]
    fn normalize_trims_whitespace() {
        assert_eq!(normalize_pattern("  src/main.rs  "), "src/main.rs");
    }

    #[test]
    fn normalize_identity_for_clean_paths() {
        assert_eq!(normalize_pattern("src/main.rs"), "src/main.rs");
        assert_eq!(normalize_pattern("Cargo.toml"), "Cargo.toml");
    }

    #[test]
    fn normalize_strips_trailing_slash() {
        assert_eq!(normalize_pattern("src/"), "src");
        assert_eq!(normalize_pattern("src/api/"), "src/api");
        assert_eq!(normalize_pattern("/"), "");
    }

    #[test]
    fn normalize_collapses_dot_dot() {
        assert_eq!(normalize_pattern("src/../docs/readme.md"), "docs/readme.md");
        assert_eq!(
            normalize_pattern("app/models/../../api/users.py"),
            "api/users.py"
        );
        assert_eq!(normalize_pattern("../evil"), "evil");
        assert_eq!(normalize_pattern("../../evil"), "evil");
    }

    // ── has_glob_meta tests ──────────────────────────────────────────

    #[test]
    fn has_glob_meta_detects_metacharacters() {
        assert!(has_glob_meta("*.rs"));
        assert!(has_glob_meta("src/**"));
        assert!(has_glob_meta("file?.txt"));
        assert!(has_glob_meta("[abc].rs"));
        assert!(has_glob_meta("{a,b}.rs"));
    }

    #[test]
    fn has_glob_meta_false_for_literals() {
        assert!(!has_glob_meta("src/main.rs"));
        assert!(!has_glob_meta("Cargo.toml"));
        assert!(!has_glob_meta(""));
    }

    // ── CompiledPattern basic tests ──────────────────────────────────

    #[test]
    fn compiled_pattern_normalized_accessor() {
        let p = CompiledPattern::new("./src/main.rs");
        assert_eq!(p.normalized(), "src/main.rs");
    }

    #[test]
    fn compiled_pattern_is_glob() {
        assert!(CompiledPattern::new("src/**").is_glob());
        assert!(CompiledPattern::new("*.rs").is_glob());
        assert!(!CompiledPattern::new("src/main.rs").is_glob());
        assert!(!CompiledPattern::new("Cargo.toml").is_glob());
    }

    #[test]
    fn first_literal_segment_with_prefix() {
        assert_eq!(
            CompiledPattern::new("src/api/*.rs").first_literal_segment(),
            Some("src")
        );
        assert_eq!(
            CompiledPattern::new("docs/readme.md").first_literal_segment(),
            Some("docs")
        );
    }

    #[test]
    fn first_literal_segment_none_for_root_globs() {
        assert_eq!(CompiledPattern::new("*.rs").first_literal_segment(), None);
        assert_eq!(CompiledPattern::new("**").first_literal_segment(), None);
        assert_eq!(
            CompiledPattern::new("**/*.rs").first_literal_segment(),
            None
        );
    }

    #[test]
    fn first_literal_segment_single_file() {
        assert_eq!(
            CompiledPattern::new("Cargo.toml").first_literal_segment(),
            Some("Cargo.toml")
        );
    }

    // ── CompiledPattern::matches tests ───────────────────────────────

    #[test]
    fn matches_glob_against_path() {
        let p = CompiledPattern::new("src/**/*.rs");
        assert!(p.matches("src/main.rs"));
        assert!(p.matches("src/db/schema.rs"));
        assert!(!p.matches("docs/readme.md"));
    }

    #[test]
    fn matches_exact_path() {
        let p = CompiledPattern::new("src/main.rs");
        assert!(p.matches("src/main.rs"));
        assert!(!p.matches("src/lib.rs"));
    }

    #[test]
    fn matches_returns_false_for_invalid_glob() {
        let p = CompiledPattern::new("[abc");
        assert!(!p.matches("abc"));
    }

    // ── CompiledPattern::overlaps tests ──────────────────────────────

    #[test]
    fn overlaps_exact_same_path() {
        let a = CompiledPattern::new("src/main.rs");
        let b = CompiledPattern::new("src/main.rs");
        assert!(a.overlaps(&b));
    }

    #[test]
    fn overlaps_exact_different_paths() {
        let a = CompiledPattern::new("src/main.rs");
        let b = CompiledPattern::new("src/lib.rs");
        assert!(!a.overlaps(&b));
    }

    #[test]
    fn overlaps_exact_prefix_paths_do_not_overlap() {
        let a = CompiledPattern::new("src/main");
        let b = CompiledPattern::new("src/main.rs");
        assert!(!a.overlaps(&b));
        assert!(!b.overlaps(&a));
    }

    #[test]
    fn overlaps_exact_directory_prefix_paths_overlap() {
        let a = CompiledPattern::new("src");
        let b = CompiledPattern::new("src/main.rs");
        assert!(a.overlaps(&b));
        assert!(b.overlaps(&a));

        let c = CompiledPattern::new("src/");
        assert!(c.overlaps(&b));
        assert!(b.overlaps(&c));
    }

    #[test]
    fn overlaps_glob_contains_exact() {
        let glob = CompiledPattern::new("src/**");
        let exact = CompiledPattern::new("src/main.rs");
        assert!(glob.overlaps(&exact));
        assert!(exact.overlaps(&glob));
    }

    #[test]
    fn overlaps_disjoint_globs_different_prefix() {
        let a = CompiledPattern::new("src/*.rs");
        let b = CompiledPattern::new("docs/*.md");
        assert!(!a.overlaps(&b));
    }

    #[test]
    fn overlaps_detects_intersecting_simple_globs() {
        let a = CompiledPattern::new("src/a*");
        let b = CompiledPattern::new("src/*b");
        assert!(a.overlaps(&b));
    }

    #[test]
    fn overlaps_recursive_globs_with_disjoint_suffixes_do_not_overlap() {
        let a = CompiledPattern::new("src/**/*.rs");
        let b = CompiledPattern::new("src/**/*.txt");
        assert!(!a.overlaps(&b));
        assert!(!b.overlaps(&a));
    }

    #[test]
    fn overlaps_single_level_glob_does_not_hit_deeper_exact_path() {
        let a = CompiledPattern::new("src/auth/*");
        let b = CompiledPattern::new("src/auth/sub/file.rs");
        assert!(!a.overlaps(&b));
        assert!(!b.overlaps(&a));
    }

    // ── segments_overlap tests ───────────────────────────────────────

    #[test]
    fn segments_overlap_recursive_fast_path() {
        let a = CompiledPattern::new("src/**");
        let b = CompiledPattern::new("src/main.rs");
        assert!(segments_overlap(a.segments(), b.segments()));

        let c = CompiledPattern::new("**/*.rs");
        let d = CompiledPattern::new("src/*.rs");
        assert!(segments_overlap(c.segments(), d.segments()));
    }

    #[test]
    fn segments_overlap_different_depth() {
        // Different segment counts without ** → disjoint
        let a = CompiledPattern::new("src/*.rs");
        let b = CompiledPattern::new("src/deep/nested/*.rs");
        assert!(!segments_overlap(a.segments(), b.segments()));
    }

    #[test]
    fn segments_overlap_same_depth_disjoint_literal() {
        let a = CompiledPattern::new("src/alpha/*.rs");
        let b = CompiledPattern::new("docs/beta/*.rs");
        assert!(!segments_overlap(a.segments(), b.segments()));
    }

    #[test]
    fn segments_overlap_same_depth_disjoint_simple_globs() {
        let a = CompiledPattern::new("src/*.rs");
        let b = CompiledPattern::new("src/*.txt");
        assert!(!segments_overlap(a.segments(), b.segments()));
    }

    #[test]
    fn segments_overlap_same_depth_intersecting_simple_globs() {
        let a = CompiledPattern::new("src/a*");
        let b = CompiledPattern::new("src/*b");
        assert!(segments_overlap(a.segments(), b.segments()));
    }

    #[test]
    fn segments_overlap_single_level_glob_does_not_match_deeper_exact_path() {
        let a = CompiledPattern::new("src/auth/*");
        let b = CompiledPattern::new("src/auth/sub/file.rs");
        assert!(!segments_overlap(a.segments(), b.segments()));
        assert!(!segments_overlap(b.segments(), a.segments()));
    }

    // ── segment_pair_overlaps tests ──────────────────────────────────

    #[test]
    fn segment_pair_both_equal() {
        let s1 = PatternSegment::Literal("src".to_string());
        let s2 = PatternSegment::Literal("src".to_string());
        assert!(s1.overlaps(&s2));
    }

    #[test]
    fn segment_pair_both_globs_detects_disjoint_simple_patterns() {
        let s1 = PatternSegment::Glob {
            raw: "*.rs".to_string(),
            matcher: GlobBuilder::new("*.rs")
                .literal_separator(true)
                .build()
                .unwrap()
                .compile_matcher(),
        };
        let s2 = PatternSegment::Glob {
            raw: "*.txt".to_string(),
            matcher: GlobBuilder::new("*.txt")
                .literal_separator(true)
                .build()
                .unwrap()
                .compile_matcher(),
        };
        assert!(!s1.overlaps(&s2));
    }

    #[test]
    fn segment_pair_both_globs_detects_intersection_when_witness_exists() {
        let s1 = PatternSegment::Glob {
            raw: "a*".to_string(),
            matcher: GlobBuilder::new("a*")
                .literal_separator(true)
                .build()
                .unwrap()
                .compile_matcher(),
        };
        let s2 = PatternSegment::Glob {
            raw: "*b".to_string(),
            matcher: GlobBuilder::new("*b")
                .literal_separator(true)
                .build()
                .unwrap()
                .compile_matcher(),
        };
        assert!(s1.overlaps(&s2));
    }

    #[test]
    fn segment_pair_glob_matches_literal() {
        let s1 = PatternSegment::Glob {
            raw: "*.rs".to_string(),
            matcher: GlobBuilder::new("*.rs")
                .literal_separator(true)
                .build()
                .unwrap()
                .compile_matcher(),
        };
        let s2 = PatternSegment::Literal("main.rs".to_string());
        assert!(s1.overlaps(&s2));
        assert!(s2.overlaps(&s1));
    }

    #[test]
    fn segment_pair_glob_no_match_literal() {
        let s1 = PatternSegment::Glob {
            raw: "*.rs".to_string(),
            matcher: GlobBuilder::new("*.rs")
                .literal_separator(true)
                .build()
                .unwrap()
                .compile_matcher(),
        };
        let s2 = PatternSegment::Literal("readme.md".to_string());
        assert!(!s1.overlaps(&s2));
        assert!(!s2.overlaps(&s1));
    }

    #[test]
    fn segment_pair_both_literal_unequal() {
        let s1 = PatternSegment::Literal("src".to_string());
        let s2 = PatternSegment::Literal("docs".to_string());
        assert!(!s1.overlaps(&s2));
    }

    // ── patterns_overlap convenience function ────────────────────────

    #[test]
    fn patterns_overlap_convenience_fn() {
        assert!(patterns_overlap("src/**", "src/main.rs"));
        assert!(!patterns_overlap("src/*.rs", "docs/*.md"));
        assert!(patterns_overlap("./src/main.rs", "src/main.rs"));
    }

    #[test]
    fn patterns_overlap_repeated_calls_are_stable() {
        for _ in 0..32 {
            assert!(patterns_overlap("src/**/*.rs", "src/main.rs"));
            assert!(!patterns_overlap("docs/*.md", "src/main.rs"));
            assert!(patterns_overlap("src", "src/main.rs"));
        }
    }

    #[test]
    fn patterns_overlap_respects_single_level_glob_depth() {
        assert!(!patterns_overlap("src/auth/*", "src/auth/sub/file.rs"));
        assert!(patterns_overlap("src/*/foo.rs", "src/bar/*.rs"));
    }

    #[test]
    fn patterns_overlap_rejects_disjoint_simple_sibling_globs() {
        assert!(!patterns_overlap("src/*.rs", "src/*.txt"));
        assert!(!patterns_overlap("src/**/*.rs", "src/**/*.txt"));
    }

    #[test]
    fn patterns_overlap_cache_eviction_preserves_correctness() {
        for i in 0..(PATTERN_CACHE_CAPACITY + 64) {
            let left = format!("dir{i}/**/*.rs");
            let right = format!("dir{i}/main.rs");
            assert!(patterns_overlap(&left, &right));
        }
        assert!(patterns_overlap("src/**/*.rs", "src/main.rs"));
        assert!(!patterns_overlap("src/*.rs", "docs/readme.md"));
    }

    #[test]
    fn pattern_cache_bounds_retained_payload_under_literal_churn() {
        let budget = 64 * 1024;
        let mut cache = PatternCache::new(PATTERN_CACHE_CAPACITY, budget, 128);
        let first = cache.get_or_insert(&format!("first/{}", "x".repeat(2048)));
        for index in 0..512 {
            let raw = format!("project-{index}/{}", "x".repeat(2048));
            let pattern = cache.get_or_insert(&raw);
            assert_eq!(pattern.normalized(), raw);
            assert!(pattern.matches(&raw));
            assert!(cache.retained_bytes <= budget);
            assert_eq!(cache.entries.len(), cache.order.len());
            assert_eq!(
                cache.retained_bytes,
                cache
                    .entries
                    .values()
                    .map(|entry| entry.retained_bytes)
                    .sum::<usize>()
            );
        }
        // All 512 keys fit the old count-only cache: their two raw copies
        // alone retained over 2 MiB, even before normalized/segment storage.
        assert!(cache.entries.len() < 512);
        assert!(!cache.entries.contains_key(first.normalized()));
        assert!(first.matches(&format!("first/{}", "x".repeat(2048))));
    }

    #[test]
    fn pattern_cache_oversized_inputs_stay_correct_without_displacing_hot_patterns() {
        let mut cache = PatternCache::new(16, PATTERN_CACHE_MAX_BYTES, 128);
        let hot = cache.get_or_insert("src/*.rs");
        let before = cache.retained_bytes;
        let raw_inputs = [
            "x".repeat(PATTERN_CACHE_MAX_KEY_BYTES + 1),
            format!("{}src/main.rs", "./".repeat(PATTERN_CACHE_MAX_KEY_BYTES)),
            format!("{}*.rs", "src/".repeat(PATTERN_CACHE_MAX_KEY_BYTES / 2)),
        ];
        for raw in raw_inputs {
            let uncached = cache.get_or_insert(&raw);
            let direct = CompiledPattern::new(&raw);
            assert_eq!(uncached.normalized(), direct.normalized());
            assert_eq!(uncached.is_matchable(), direct.is_matchable());
            assert_eq!(uncached.overlaps(&hot), direct.overlaps(&hot));
            assert!(!cache.entries.contains_key(&raw));
            assert_eq!(cache.retained_bytes, before);
            assert_eq!(cache.entries.len(), 1);
        }
        assert!(Arc::ptr_eq(&hot, &cache.get_or_insert("src/*.rs")));
    }

    #[test]
    fn pattern_cache_accounts_for_compiled_matchers_and_segment_buffers() {
        let raw = "src/*/lib/*.rs";
        let compiled = CompiledPattern::new(raw);
        let (cost, matchers) = compiled.cache_cost(raw.len());
        assert_eq!(matchers, 3, "whole glob and two glob segments");
        assert!(cost >= 3 * 1024);

        let mut too_small = PatternCache::new(16, cost - 1, matchers);
        let uncached = too_small.get_or_insert(raw);
        assert!(uncached.matches("src/one/lib/main.rs"));
        assert!(too_small.entries.is_empty());
        assert_eq!(too_small.retained_bytes, 0);

        let mut exact = PatternCache::new(16, cost, matchers);
        let retained = exact.get_or_insert(raw);
        assert_eq!(exact.retained_bytes, cost);
        assert_eq!(exact.retained_matchers, matchers);
        assert!(Arc::ptr_eq(&retained, &exact.get_or_insert(raw)));

        // Even without glob engines, many short segments own a large vector.
        let deep = CompiledPattern::new(&"a/".repeat(100));
        let shallow = CompiledPattern::new(&"a".repeat(200));
        assert!(deep.cache_cost(200).0 > shallow.cache_cost(200).0);
    }

    #[test]
    fn pattern_cache_limits_matcher_count_and_keeps_returned_handles_valid() {
        let mut cache = PatternCache::new(16, PATTERN_CACHE_MAX_BYTES, 2);
        let first = cache.get_or_insert("first/*.rs");
        for index in 0..32 {
            let raw = format!("project-{index}/*.rs");
            let pattern = cache.get_or_insert(&raw);
            assert!(pattern.matches(&format!("project-{index}/main.rs")));
            assert_eq!(cache.entries.len(), 1);
            assert_eq!(cache.retained_matchers, 2);
        }
        assert!(first.matches("first/main.rs"));
        assert!(!cache.entries.contains_key("first/*.rs"));
        let before = cache.retained_bytes;
        assert!(cache.get_or_insert("src/*/*.rs").matches("src/lib/main.rs"));
        assert_eq!(cache.retained_bytes, before);
        assert_eq!(cache.entries.len(), 1);
    }

    #[test]
    fn pattern_cache_keeps_a_swarm_reservation_working_set_hot() {
        let mut cache = PatternCache::new(
            PATTERN_CACHE_CAPACITY,
            PATTERN_CACHE_MAX_BYTES,
            PATTERN_CACHE_MAX_MATCHERS,
        );
        // A hundred agents can each hold several independently compiled globs.
        // The byte estimate must not turn their next conflict scan into a full
        // recompilation: retain both the whole-path and per-segment matchers.
        let held: Vec<_> = (0..512)
            .map(|index| {
                let raw = format!("src/component-{index}/**/*.rs");
                let compiled = cache.get_or_insert(&raw);
                (raw, compiled)
            })
            .collect();
        assert_eq!(cache.entries.len(), held.len());
        assert!(cache.retained_bytes <= PATTERN_CACHE_MAX_BYTES);
        for (raw, compiled) in held {
            assert!(Arc::ptr_eq(&compiled, &cache.get_or_insert(&raw)));
        }
    }

    #[test]
    fn pattern_cache_preserves_lru_accounting_and_allows_zero_capacity() {
        let mut cache = PatternCache::new(2, PATTERN_CACHE_MAX_BYTES, 2);
        let first = cache.get_or_insert("first");
        let second = cache.get_or_insert("second");
        let initial_bytes = cache.retained_bytes;
        assert!(Arc::ptr_eq(&first, &cache.get_or_insert("first")));
        assert_eq!(cache.retained_bytes, initial_bytes);
        assert_eq!(cache.order.len(), 2);
        let third = cache.get_or_insert("third");
        assert!(!cache.entries.contains_key("second"));
        assert!(second.matches("second"));
        assert_eq!(
            cache.retained_bytes,
            first.cache_cost("first".len()).0 + third.cache_cost("third".len()).0
        );

        for (entries, bytes, matchers) in [(0, 1024, 2), (2, 0, 2), (2, 1024 * 1024, 0)] {
            let mut disabled = PatternCache::new(entries, bytes, matchers);
            assert!(disabled.get_or_insert("src/*.rs").matches("src/main.rs"));
            assert!(disabled.entries.is_empty());
            assert!(disabled.order.is_empty());
            assert_eq!(disabled.retained_bytes, 0);
            assert_eq!(disabled.retained_matchers, 0);
        }
    }

    // ── edge cases ───────────────────────────────────────────────────

    #[test]
    fn empty_pattern() {
        let p = CompiledPattern::new("");
        assert_eq!(p.normalized(), "");
        assert!(!p.is_glob());
        assert_eq!(p.first_literal_segment(), None);
    }

    #[test]
    fn overlaps_self() {
        let p = CompiledPattern::new("src/**/*.rs");
        assert!(p.overlaps(&p));
    }

    #[test]
    fn star_glob_single_level() {
        // *.rs should not match nested paths (literal_separator = true)
        let p = CompiledPattern::new("*.rs");
        assert!(p.matches("main.rs"));
        assert!(!p.matches("src/main.rs"));
    }

    #[test]
    fn question_mark_glob() {
        let p = CompiledPattern::new("file?.txt");
        assert!(p.matches("file1.txt"));
        assert!(p.matches("fileA.txt"));
        assert!(!p.matches("file12.txt"));
    }

    #[test]
    fn brace_expansion_glob() {
        let p = CompiledPattern::new("src/*.{rs,toml}");
        assert!(p.matches("src/main.rs"));
        assert!(p.matches("src/Cargo.toml"));
        assert!(!p.matches("src/readme.md"));
    }

    #[test]
    fn cross_segment_alternation_overlaps_globs_with_a_shared_path() {
        for (left, right, witness) in [
            ("{src/lib,tests}/foo.rs", "src/**", "src/lib/foo.rs"),
            (
                "src/{lib/foo,bar}/file.rs",
                "src/**/file.rs",
                "src/lib/foo/file.rs",
            ),
            (
                "src/{api/v1,api/v2}/handler.rs",
                "src/api/*/*.rs",
                "src/api/v2/handler.rs",
            ),
            (
                "{src/lib,docs/examples}/a*.rs",
                "src/**/api.rs",
                "src/lib/api.rs",
            ),
        ] {
            let left_pattern = CompiledPattern::new(left);
            let right_pattern = CompiledPattern::new(right);
            assert!(
                left_pattern.is_matchable(),
                "left glob must compile: {left}"
            );
            assert!(
                right_pattern.is_matchable(),
                "right glob must compile: {right}"
            );
            // The actual glob matchers establish a concrete intersection
            // independently of the overlap algorithm and its decomposition.
            assert!(left_pattern.matches(witness), "{left} must match {witness}");
            assert!(
                right_pattern.matches(witness),
                "{right} must match {witness}"
            );
            assert!(left_pattern.overlaps(&right_pattern), "{left} vs {right}");
            assert!(right_pattern.overlaps(&left_pattern), "{right} vs {left}");
            assert!(patterns_overlap(left, right), "cached {left} vs {right}");
            assert!(patterns_overlap(right, left), "cached {right} vs {left}");
        }
    }

    #[test]
    fn cross_segment_alternation_cannot_hide_a_reserved_directory() {
        let glob = CompiledPattern::new("{src/lib,tests}/foo.rs");
        let directory = CompiledPattern::new("src/lib");
        assert!(glob.matches("src/lib/foo.rs"));
        assert!(glob.overlaps(&directory));
        assert!(directory.overlaps(&glob));
    }

    #[test]
    fn cross_segment_alternation_preserves_proven_disjointness_and_invalid_globs() {
        let glob = CompiledPattern::new("src/{api/v1,api/v2}/handler.rs");
        let other_root = CompiledPattern::new("docs/**");
        assert!(glob.is_matchable());
        assert!(!glob.overlaps(&other_root));
        assert!(!other_root.overlaps(&glob));

        let invalid = CompiledPattern::new("src/{api/v1,api/v2/handler.rs");
        let candidate = CompiledPattern::new("src/**/handler.rs");
        assert!(!invalid.is_matchable());
        assert!(!invalid.overlaps(&candidate));
        assert!(!candidate.overlaps(&invalid));
    }

    #[test]
    fn proven_overlap_requires_evidence_instead_of_conservative_conflicts() {
        let glob = CompiledPattern::new("src/{api/v1,api/v2}/handler.rs");
        let unrelated = CompiledPattern::new("src/private");
        assert!(
            glob.overlaps(&unrelated),
            "conflict detection stays conservative"
        );
        assert!(!glob.proves_overlap(&unrelated));
        assert!(!unrelated.proves_overlap(&glob));

        let concrete = CompiledPattern::new("src/api/v1/handler.rs");
        assert!(glob.matches(concrete.normalized()));
        assert!(glob.proves_overlap(&concrete));
        assert!(concrete.proves_overlap(&glob));
        let directory = CompiledPattern::new("src");
        assert!(directory.proves_overlap(&glob));
        assert!(glob.proves_overlap(&directory));

        let invalid = CompiledPattern::new("src/[");
        assert!(!invalid.is_matchable());
        assert!(!directory.proves_overlap(&invalid));
        assert!(!invalid.proves_overlap(&directory));
        assert!(!invalid.proves_overlap(&invalid));

        let other_glob = CompiledPattern::new("src/**/handler.rs");
        assert!(glob.overlaps(&other_glob));
        assert!(!glob.proves_overlap(&other_glob));
        assert!(!other_glob.proves_overlap(&glob));
        assert!(glob.proves_overlap(&glob));
    }

    #[test]
    fn reservation_selection_does_not_expand_with_conservative_conflicts() {
        let glob = CompiledPattern::new("src/{api/v1,api/v2}/handler.rs");
        let unrelated = CompiledPattern::new("src/private");
        assert!(glob.overlaps(&unrelated));
        assert!(!glob.overlaps_for_selection(&unrelated));
        assert!(!unrelated.overlaps_for_selection(&glob));

        for selected in [
            "src/api/v1/handler.rs",
            "src",
            "src/{api/v1,api/v2}/handler.rs",
        ] {
            let selected = CompiledPattern::new(selected);
            assert!(glob.overlaps_for_selection(&selected));
            assert!(selected.overlaps_for_selection(&glob));
        }

        // Existing supported glob filters remain symmetric: lease selection
        // can express whole subtrees and intersecting simple glob patterns.
        for (held, filter) in [
            ("src/**", "src/main.rs"),
            ("src/**/handler.rs", "src/api/*.rs"),
            ("src/a*.rs", "src/*b.rs"),
        ] {
            let held = CompiledPattern::new(held);
            let filter = CompiledPattern::new(filter);
            assert!(held.overlaps_for_selection(&filter));
            assert!(filter.overlaps_for_selection(&held));
        }
    }

    #[test]
    fn compiled_pattern_debug_impl() {
        let p = CompiledPattern::new("src/**");
        let debug = format!("{p:?}");
        assert!(debug.contains("src/**"));
    }

    #[test]
    fn compiled_pattern_clone() {
        let p = CompiledPattern::new("src/**/*.rs");
        let cloned = p.clone();
        assert_eq!(cloned.normalized(), p.normalized());
        assert_eq!(cloned.is_glob(), p.is_glob());
    }

    // Independent oracle: intersect two small token automata using explicit
    // epsilon/consuming transitions, rather than the production DP recurrence.
    fn automaton_overlap(left: &[SimpleGlobToken], right: &[SimpleGlobToken]) -> bool {
        use std::collections::HashSet;

        let mut pending = vec![(0, 0)];
        let mut seen = HashSet::new();
        while let Some((i, j)) = pending.pop() {
            if !seen.insert((i, j)) {
                continue;
            }
            if i == left.len() && j == right.len() {
                return true;
            }
            let a = left.get(i);
            let b = right.get(j);
            let repeat_a = a == Some(&SimpleGlobToken::AnyString);
            let repeat_b = b == Some(&SimpleGlobToken::AnyString);
            if repeat_a {
                pending.push((i + 1, j));
            }
            if repeat_b {
                pending.push((i, j + 1));
            }
            if let (Some(a), Some(b)) = (a, b) {
                let compatible = match (a, b) {
                    (SimpleGlobToken::Literal(a), SimpleGlobToken::Literal(b)) => a == b,
                    _ => true,
                };
                if compatible {
                    pending.push((i + usize::from(!repeat_a), j + usize::from(!repeat_b)));
                }
            }
        }
        false
    }

    fn short_token_patterns() -> Vec<Vec<SimpleGlobToken>> {
        let alphabet = [
            SimpleGlobToken::Literal('a'),
            SimpleGlobToken::Literal('b'),
            SimpleGlobToken::AnyChar,
            SimpleGlobToken::AnyString,
        ];
        let mut patterns = Vec::new();
        for length in 0_u32..=3 {
            for mut code in 0..alphabet.len().pow(length) {
                let mut pattern = Vec::new();
                for _ in 0..length {
                    pattern.push(alphabet[code % alphabet.len()]);
                    code /= alphabet.len();
                }
                patterns.push(pattern);
            }
        }
        patterns
    }

    #[test]
    fn token_overlap_matches_independent_automaton_exhaustively() {
        let patterns = short_token_patterns();
        for left in &patterns {
            for right in &patterns {
                let expected = automaton_overlap(left, right);
                assert_eq!(simple_glob_tokens_overlap(left, right), expected);
                assert_eq!(simple_glob_tokens_overlap(right, left), expected);
            }
        }
    }

    #[test]
    fn path_overlap_matches_independent_automaton_exhaustively() {
        let tokens = short_token_patterns();
        let paths: Vec<Vec<PatternSegment>> = tokens
            .iter()
            .map(|pattern| {
                pattern
                    .iter()
                    .map(|token| match token {
                        SimpleGlobToken::Literal(ch) => PatternSegment::Literal(ch.to_string()),
                        SimpleGlobToken::AnyString => PatternSegment::Recursive,
                        SimpleGlobToken::AnyChar => PatternSegment::Glob {
                            raw: "?".to_string(),
                            matcher: GlobBuilder::new("?")
                                .literal_separator(true)
                                .build()
                                .unwrap()
                                .compile_matcher(),
                        },
                    })
                    .collect()
            })
            .collect();
        for (i, left) in paths.iter().enumerate() {
            for (j, right) in paths.iter().enumerate() {
                assert_eq!(
                    segments_overlap(left, right),
                    automaton_overlap(&tokens[i], &tokens[j])
                );
            }
        }
    }

    #[test]
    fn long_fixed_width_tokens_need_no_quadratic_workspace() {
        let left = vec![SimpleGlobToken::Literal('a'); 100_000];
        let any = vec![SimpleGlobToken::AnyChar; 100_000];
        assert!(simple_glob_tokens_overlap(&left, &any));
        assert!(!simple_glob_tokens_overlap(&left, &any[..99_999]));
        let mut different = left.clone();
        different[99_999] = SimpleGlobToken::Literal('b');
        assert!(!simple_glob_tokens_overlap(&left, &different));
    }

    #[test]
    fn long_repeat_pattern_runs_on_a_small_stack() {
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let mut left = vec![SimpleGlobToken::AnyString];
                left.extend(std::iter::repeat_n(SimpleGlobToken::Literal('a'), 50_000));
                left.extend([SimpleGlobToken::Literal('b'), SimpleGlobToken::AnyString]);
                let right = [
                    SimpleGlobToken::Literal('a'),
                    SimpleGlobToken::AnyString,
                    SimpleGlobToken::Literal('b'),
                ];
                assert!(simple_glob_tokens_overlap(&left, &right));
                assert!(simple_glob_tokens_overlap(&right, &left));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn deep_recursive_path_runs_on_a_small_stack() {
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let mut left = vec![PatternSegment::Recursive];
                left.extend(std::iter::repeat_n(
                    PatternSegment::Literal("part".to_string()),
                    20_000,
                ));
                left.extend([
                    PatternSegment::Literal("end".to_string()),
                    PatternSegment::Recursive,
                ]);
                let right = [
                    PatternSegment::Literal("start".to_string()),
                    PatternSegment::Recursive,
                    PatternSegment::Literal("end".to_string()),
                ];
                assert!(segments_overlap(&left, &right));
                assert!(segments_overlap(&right, &left));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn anchored_mismatches_are_rejected_before_grid_work() {
        use std::cell::Cell;

        for (left, right) in [
            (format!("a*{}*", "a".repeat(10_000)), "b*a*".to_string()),
            (format!("*{}*a", "a".repeat(10_000)), "*a*b".to_string()),
        ] {
            let left = parse_simple_glob_tokens(&left).unwrap();
            let right = parse_simple_glob_tokens(&right).unwrap();
            let comparisons = Cell::new(0_usize);
            assert!(!sequence_patterns_overlap(
                &left,
                &right,
                |token| *token == SimpleGlobToken::AnyString,
                |a, b| {
                    comparisons.set(comparisons.get() + 1);
                    a == b
                },
            ));
            assert_eq!(comparisons.get(), 1);
        }
    }

    #[test]
    fn nullable_and_repeated_wildcards_preserve_overlap_semantics() {
        for (left, right, expected) in [
            ("**", "", true),
            ("*a*", "", false),
            ("*", "a*", true),
            ("?", "", false),
            ("*a", "*b", false),
            ("a*", "*b", true),
            ("a**b", "a*b", true),
        ] {
            assert_eq!(simple_glob_patterns_overlap(left, right), Some(expected));
            assert_eq!(simple_glob_patterns_overlap(right, left), Some(expected));
        }
    }

    #[test]
    fn unicode_directory_prefix_checks_never_split_a_scalar() {
        for (prefix, full) in [("a", "é/file"), ("é", "猫/file"), ("abc", "🦀/file")] {
            assert!(!full.is_char_boundary(prefix.len()));
            assert!(!is_directory_prefix(prefix, full));
            assert!(!patterns_overlap(prefix, full));
            assert!(!patterns_overlap(full, prefix));
        }
    }

    #[test]
    fn directory_prefix_keeps_unicode_ancestors_and_platform_case_rules() {
        assert!(is_directory_prefix("", "猫/file"));
        assert!(is_directory_prefix("猫", "猫/file"));
        assert!(!is_directory_prefix("猫", "猫"));
        assert!(!is_directory_prefix("src", "source/file"));
        assert!(!is_directory_prefix("src/long", "src"));
        assert_eq!(
            is_directory_prefix("Src", "src/file"),
            cfg!(any(target_os = "macos", target_os = "windows"))
        );
    }

    #[test]
    fn compiled_deep_paths_keep_glob_intersection_and_suffix_separation() {
        let prefix = "part/".repeat(256);
        assert!(patterns_overlap(
            &format!("{prefix}a*"),
            &format!("{prefix}*b")
        ));
        assert!(!patterns_overlap(
            &format!("{prefix}**/*.rs"),
            &format!("{prefix}**/*.txt")
        ));
        assert!(!patterns_overlap(
            &format!("{prefix}*"),
            &format!("{prefix}nested/file")
        ));
    }
}
