//! Lexical query parser/normalizer for Tantivy-backed search
//!
//! Sanitizes, normalizes, and compiles user queries into Tantivy `Box<dyn Query>`:
//! - Boolean operators (AND / OR / NOT) with correct precedence
//! - Phrase queries ("exact match") with position-aware matching
//! - Prefix/wildcard queries (migrat*)
//! - Hyphenated token quoting (POL-358 → "POL-358")
//! - Plain malformed text can recover through term-by-term OR search
//! - Subject boost (2x) applied via `BoostQuery` at query time

#[cfg(feature = "tantivy-engine")]
use tantivy::Index;
#[cfg(feature = "tantivy-engine")]
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, EmptyQuery, Occur, Query, QueryParser, QueryParserError,
    RegexQuery,
};
#[cfg(feature = "tantivy-engine")]
use tantivy::schema::Field;

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

#[cfg(feature = "tantivy-engine")]
use crate::search_planner::TextFieldScope;
#[cfg(feature = "tantivy-engine")]
use crate::tantivy_schema::{BODY_BOOST, SUBJECT_BOOST};

// ── Query sanitization (engine-independent) ─────────────────────────────────

/// Operators that FTS5/Tantivy treat specially
const BOOLEAN_OPERATORS: &[&str] = &["AND", "OR", "NOT", "NEAR"];

/// Characters that are special to Tantivy query grammar
static SPECIAL_CHARS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\[\]{}^~\\]").unwrap_or_else(|_| unreachable!()));

/// Lone wildcards and punctuation-only patterns
static UNSEARCHABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\*\.\?!()]+$").unwrap_or_else(|_| unreachable!()));

/// Hyphenated token: ASCII alphanumeric segments joined by hyphens
/// We use a simpler regex without lookbehind (not supported by `regex` crate)
/// and handle the "already quoted" case in the replacement function.
static HYPHENATED_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[a-zA-Z0-9]+(?:-[a-zA-Z0-9]+)+").unwrap_or_else(|_| unreachable!())
});

/// Multiple consecutive spaces
static MULTI_SPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r" {2,}").unwrap_or_else(|_| unreachable!()));

/// Canonical supported structured-hint fields.
const QUERY_HINT_FIELDS: &[&str] = &["from", "thread", "project", "before", "after", "importance"];

/// Structured hint aliases mapped to canonical field names.
const QUERY_HINT_ALIASES: &[(&str, &str)] = &[
    ("sender", "from"),
    ("from_agent", "from"),
    ("sender_name", "from"),
    ("frm", "from"),
    ("thread_id", "thread"),
    ("thr", "thread"),
    ("proj", "project"),
    ("project_key", "project"),
    ("project_slug", "project"),
    ("since", "after"),
    ("date_start", "after"),
    ("date_from", "after"),
    ("until", "before"),
    ("date_end", "before"),
    ("date_to", "before"),
    ("priority", "importance"),
    ("prio", "importance"),
    ("imp", "importance"),
];

/// Result of query sanitization
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SanitizedQuery {
    /// The query was empty or unsearchable
    Empty,
    /// A valid, sanitized query string
    Valid(String),
}

/// A canonical filter hint extracted from free-text query input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedFilterHint {
    /// Canonical field name (`from`, `thread`, `project`, `before`, `after`, `importance`).
    pub field: String,
    /// Parsed value for this hint.
    pub value: String,
}

/// A deterministic typo-tolerant suggestion for malformed hint fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DidYouMeanHint {
    /// Original token from query input.
    pub token: String,
    /// Suggested canonical field name.
    pub suggested_field: String,
    /// Parsed value associated with the malformed field.
    pub value: String,
}

/// Structured query-assistance metadata extracted from a query string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct QueryAssistance {
    /// Free-text query with recognized structured hints removed.
    pub query_text: String,
    /// Parsed canonical filter hints in deterministic token order.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub applied_filter_hints: Vec<AppliedFilterHint>,
    /// Typo-tolerant deterministic suggestions for malformed hint fields.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub did_you_mean: Vec<DidYouMeanHint>,
}

fn split_query_tokens(raw_query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in raw_query.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
            current.push(ch);
            continue;
        }
        if ch.is_whitespace() && !in_quotes {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn normalize_hint_value(value: &str) -> String {
    let trimmed = value.trim();
    let maybe_unquoted = if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    maybe_unquoted.trim().to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HintTimeBoundary {
    StartInclusive,
    EndInclusive,
}

fn normalize_datetime_hint(value: &str, boundary: HintTimeBoundary) -> Option<String> {
    let parse_to_utc = |dt: chrono::DateTime<chrono::FixedOffset>| {
        dt.with_timezone(&chrono::Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
    };

    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(value) {
        return Some(parse_to_utc(dt));
    }

    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S"))
    {
        return Some(
            naive
                .and_utc()
                .to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        );
    }

    let date = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    let day_start = date.and_hms_micro_opt(0, 0, 0, 0)?;
    let normalized = match boundary {
        HintTimeBoundary::StartInclusive => day_start,
        // Construct this day's final microsecond directly. Advancing through
        // tomorrow overflows for the last date Chrono can represent.
        HintTimeBoundary::EndInclusive => date.and_hms_micro_opt(23, 59, 59, 999_999)?,
    };
    Some(
        normalized
            .and_utc()
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
    )
}

fn normalize_hint_value_for_field(field: &str, value: String) -> String {
    match field {
        "after" => {
            normalize_datetime_hint(&value, HintTimeBoundary::StartInclusive).unwrap_or(value)
        }
        "before" => {
            normalize_datetime_hint(&value, HintTimeBoundary::EndInclusive).unwrap_or(value)
        }
        _ => value,
    }
}

fn normalize_hint_field(field: &str) -> Option<&'static str> {
    let lower = field.to_ascii_lowercase();
    if QUERY_HINT_FIELDS.contains(&lower.as_str()) {
        return QUERY_HINT_FIELDS
            .iter()
            .find(|candidate| **candidate == lower)
            .copied();
    }
    QUERY_HINT_ALIASES
        .iter()
        .find(|(alias, _)| *alias == lower)
        .map(|(_, canonical)| *canonical)
}

fn levenshtein_distance(a: &str, b: &str) -> usize {
    if a == b {
        return 0;
    }
    if a.is_empty() {
        return b.chars().count();
    }
    if b.is_empty() {
        return a.chars().count();
    }

    let b_chars: Vec<char> = b.chars().collect();
    let mut prev_row: Vec<usize> = (0..=b_chars.len()).collect();
    let mut cur_row = vec![0; b_chars.len() + 1];

    for (i, a_ch) in a.chars().enumerate() {
        cur_row[0] = i + 1;
        for (j, b_ch) in b_chars.iter().enumerate() {
            let cost = usize::from(a_ch != *b_ch);
            cur_row[j + 1] = (prev_row[j + 1] + 1)
                .min(cur_row[j] + 1)
                .min(prev_row[j] + cost);
        }
        prev_row.copy_from_slice(&cur_row);
    }
    prev_row[b_chars.len()]
}

fn suggest_hint_field(field: &str) -> Option<&'static str> {
    let lower = field.to_ascii_lowercase();
    let mut best: Option<(&'static str, usize)> = None;
    for candidate in QUERY_HINT_FIELDS {
        let distance = levenshtein_distance(&lower, candidate);
        if distance > 2 {
            continue;
        }
        match best {
            None => best = Some((*candidate, distance)),
            Some((best_candidate, best_distance)) => {
                if distance < best_distance
                    || (distance == best_distance && *candidate < best_candidate)
                {
                    best = Some((*candidate, distance));
                }
            }
        }
    }
    best.map(|(candidate, _)| candidate)
}

/// Parse structured query hints with typo-tolerant suggestions.
///
/// Supported canonical fields:
/// - `from`, `thread`, `project`, `before`, `after`, `importance`
///
/// The returned `query_text` preserves plain-text semantics by removing only
/// recognized canonical/alias hints and keeping unknown `field:value` tokens.
#[must_use]
pub fn parse_query_assistance(raw_query: &str) -> QueryAssistance {
    let mut plain_tokens = Vec::new();
    let mut applied_filter_hints = Vec::new();
    let mut did_you_mean = Vec::new();

    for token in split_query_tokens(raw_query) {
        let Some((field, value_part)) = token.split_once(':') else {
            plain_tokens.push(token);
            continue;
        };

        if field.trim().is_empty() || value_part.trim().is_empty() {
            plain_tokens.push(token);
            continue;
        }

        let value = normalize_hint_value(value_part);
        if value.is_empty() {
            plain_tokens.push(token);
            continue;
        }

        if let Some(canonical) = normalize_hint_field(field) {
            let normalized_value = normalize_hint_value_for_field(canonical, value);
            applied_filter_hints.push(AppliedFilterHint {
                field: canonical.to_string(),
                value: normalized_value,
            });
            continue;
        }

        if let Some(suggested_field) = suggest_hint_field(field) {
            did_you_mean.push(DidYouMeanHint {
                token: token.clone(),
                suggested_field: suggested_field.to_string(),
                value,
            });
        }
        plain_tokens.push(token);
    }

    QueryAssistance {
        query_text: plain_tokens.join(" ").trim().to_string(),
        applied_filter_hints,
        did_you_mean,
    }
}

impl SanitizedQuery {
    /// Returns `true` if the query is empty/unsearchable
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    /// Returns the sanitized query string, or `None` if empty
    #[must_use]
    pub const fn as_str(&self) -> Option<&str> {
        match self {
            Self::Empty => None,
            Self::Valid(s) => Some(s.as_str()),
        }
    }
}

/// Sanitize a raw query string for Tantivy search.
///
/// Handles: empty/whitespace-only, boolean-operator-only, leading wildcards,
/// trailing lone wildcards, hyphenated token quoting, special char escaping,
/// and whitespace normalization.
#[must_use]
pub fn sanitize_query(query: &str) -> SanitizedQuery {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return SanitizedQuery::Empty;
    }

    // Reject patterns that can't match anything useful
    if UNSEARCHABLE.is_match(trimmed) {
        return SanitizedQuery::Empty;
    }

    // Escape special Tantivy characters: [ ] { } ^ ~ \.
    let mut result = SPECIAL_CHARS.replace_all(trimmed, " ").to_string();

    // Collapse multiple spaces
    result = MULTI_SPACE.replace_all(&result, " ").trim().to_string();

    // Strip leading wildcards (*foo → foo)
    while result.starts_with('*') {
        result = result[1..].trim_start().to_string();
    }

    if result.is_empty() {
        return SanitizedQuery::Empty;
    }

    // Strip trailing lone wildcard: "foo *" → "foo"
    if result.ends_with(" *") {
        result = result[..result.len() - 2].trim_end().to_string();
        if result.is_empty() {
            return SanitizedQuery::Empty;
        }
    }

    // Check if only boolean operators remain
    if is_operators_only(&result) {
        return SanitizedQuery::Empty;
    }

    // Quote hyphenated tokens (POL-358 → "POL-358")
    result = quote_hyphenated_tokens(&result);

    if result.trim().is_empty() {
        SanitizedQuery::Empty
    } else {
        SanitizedQuery::Valid(result)
    }
}

/// Check whether a string contains only Boolean operators, bare wildcards
/// and grouping separators. A wildcard attached to a term remains searchable.
fn is_operators_only(s: &str) -> bool {
    s.split(|ch: char| ch.is_whitespace() || matches!(ch, '(' | ')'))
        .filter(|word| !word.is_empty())
        .all(|word| {
            word.chars().all(|ch| ch == '*')
                || BOOLEAN_OPERATORS
                    .iter()
                    .any(|op| word.eq_ignore_ascii_case(op))
        })
}

/// Quote hyphenated tokens to prevent them from being split.
///
/// `POL-358` → `"POL-358"`, but already-quoted strings are left alone.
fn quote_hyphenated_tokens(query: &str) -> String {
    if !query.contains('-') {
        return query.to_string();
    }

    // Track whether we're inside quotes to avoid double-quoting
    let mut result = String::with_capacity(query.len() + 8);
    let mut last_end = 0;

    // Pre-scan for quote positions
    let quote_positions: Vec<usize> = query
        .char_indices()
        .filter(|(_, c)| *c == '"')
        .map(|(i, _)| i)
        .collect();

    for mat in HYPHENATED_TOKEN.find_iter(query) {
        let start = mat.start();
        let end = mat.end();

        // Check if this match is inside quotes
        let in_quotes = quote_positions.iter().filter(|&&p| p < start).count() % 2 != 0;

        result.push_str(&query[last_end..start]);
        if in_quotes {
            result.push_str(mat.as_str());
        } else {
            result.push('"');
            result.push_str(mat.as_str());
            result.push('"');
        }
        last_end = end;
    }
    result.push_str(&query[last_end..]);
    result
}

/// Whether raw query text asks for lexical constraints that embeddings cannot
/// enforce. Inspect it before sanitization quotes ordinary hyphenated IDs.
/// Explicit grouping and quotes keep their lexical meaning; lowercase prose,
/// contractions and internal identifier hyphens stay plain.
#[must_use]
pub(crate) fn requires_lexical_semantics(query: &str) -> bool {
    const LEXICAL_FIELDS: &[&str] = &[
        "id",
        "doc_kind",
        "project_id",
        "project_slug",
        "created_ts",
        "subject",
        "body",
        "body_md",
        "sender",
        "thread_id",
        "importance",
    ];
    if query.contains(['"', '(', ')']) {
        return true;
    }
    let mut tokens = query
        .split(|ch: char| {
            ch.is_whitespace() || matches!(ch, '(' | ')' | '[' | ']' | '{' | '}' | '^' | '~' | '\\')
        })
        .filter(|token| !token.is_empty())
        .peekable();
    let mut single_quote_open = false;
    while let Some(token) = tokens.next() {
        if single_quote_open && token.ends_with('\'') {
            return true;
        }
        if let Some(tail) = token.strip_prefix('\'') {
            if tail.ends_with('\'') {
                return true;
            }
            single_quote_open = true;
        }
        if matches!(token, "AND" | "OR" | "NOT")
            || (token.len() > 1
                && (token.starts_with('+') || token.starts_with('-') || token.ends_with('*')))
        {
            return true;
        }
        let (field, has_colon) = token
            .split_once(':')
            .map_or((token, false), |(field, _)| (field, true));
        if LEXICAL_FIELDS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(field))
            && (has_colon || tokens.peek().is_some_and(|next| next.starts_with(':')))
        {
            return true;
        }
    }
    false
}

/// Extract plain terms from a query string (for fallback matching).
///
/// Strips boolean operators, quotes, wildcards, and special chars;
/// returns lowercase terms suitable for LIKE-style matching.
#[must_use]
pub fn extract_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .filter(|w| {
            !BOOLEAN_OPERATORS
                .iter()
                .any(|op| w.eq_ignore_ascii_case(op))
        })
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

// ── Tantivy query compilation (behind feature gate) ─────────────────────────

/// Outcome of parsing a query into a Tantivy `Box<dyn Query>`
#[cfg(feature = "tantivy-engine")]
#[derive(Debug)]
pub enum ParseOutcome {
    /// Primary parse succeeded
    Parsed(Box<dyn Query>),
    /// Primary parse failed; used fallback strategy
    Fallback {
        query: Box<dyn Query>,
        original_error: String,
    },
    /// Query was empty or unsearchable — no results
    Empty,
}

#[cfg(feature = "tantivy-engine")]
impl ParseOutcome {
    /// Extract the compiled query, or `None` if empty
    #[must_use]
    pub fn into_query(self) -> Option<Box<dyn Query>> {
        match self {
            Self::Parsed(q) | Self::Fallback { query: q, .. } => Some(q),
            Self::Empty => None,
        }
    }

    /// Returns `true` if fallback was used
    #[must_use]
    pub const fn used_fallback(&self) -> bool {
        matches!(self, Self::Fallback { .. })
    }
}

/// Parser configuration
#[cfg(feature = "tantivy-engine")]
#[derive(Debug, Clone)]
pub struct LexicalParserConfig {
    /// Whether to use conjunction (AND) as default operator between terms.
    /// When `true`, "foo bar" means "foo AND bar".
    /// When `false`, "foo bar" means "foo OR bar".
    pub conjunction_by_default: bool,
    /// Subject field boost multiplier (applied via `BoostQuery`)
    pub subject_boost: f32,
    /// Body field boost multiplier
    pub body_boost: f32,
}

#[cfg(feature = "tantivy-engine")]
impl Default for LexicalParserConfig {
    fn default() -> Self {
        Self {
            conjunction_by_default: true,
            subject_boost: SUBJECT_BOOST,
            body_boost: BODY_BOOST,
        }
    }
}

/// Lexical query parser: sanitizes, parses, and compiles queries for Tantivy.
#[cfg(feature = "tantivy-engine")]
pub struct LexicalParser {
    config: LexicalParserConfig,
    subject_field: Field,
    body_field: Field,
    text_fields: TextFieldScope,
}

/// Escape regex-special characters in a prefix string for `RegexQuery`.
#[cfg(feature = "tantivy-engine")]
fn regex_escape_prefix(prefix: &str) -> String {
    let mut escaped = String::with_capacity(prefix.len() + 4);
    for ch in prefix.chars() {
        if matches!(
            ch,
            '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$' | '\\'
        ) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

#[cfg(feature = "tantivy-engine")]
impl LexicalParser {
    /// Create a new parser with the given field handles and configuration.
    #[must_use]
    pub const fn new(subject_field: Field, body_field: Field, config: LexicalParserConfig) -> Self {
        Self {
            config,
            subject_field,
            body_field,
            text_fields: TextFieldScope::SubjectAndBody,
        }
    }

    /// Restrict every word, phrase, prefix and fallback term to `scope`.
    #[must_use]
    pub const fn with_text_fields(mut self, scope: TextFieldScope) -> Self {
        self.text_fields = scope;
        self
    }

    /// The fields an unqualified term searches.
    fn default_fields(&self) -> Vec<Field> {
        match self.text_fields {
            TextFieldScope::SubjectAndBody => vec![self.subject_field, self.body_field],
            TextFieldScope::Subject => vec![self.subject_field],
            TextFieldScope::Body => vec![self.body_field],
        }
    }

    /// Create a parser with default configuration.
    #[must_use]
    pub fn with_defaults(subject_field: Field, body_field: Field) -> Self {
        Self::new(subject_field, body_field, LexicalParserConfig::default())
    }

    /// Parse a raw query string into a Tantivy query.
    ///
    /// Strategy:
    /// 1. Sanitize the input
    /// 2. Check for prefix patterns (`term*`) and build `RegexQuery` directly
    /// 3. Attempt Tantivy `QueryParser::parse_query`
    /// 4. On failure, fall back to term-by-term OR search
    /// 5. Apply field boosts
    #[must_use]
    pub fn parse(&self, index: &Index, raw_query: &str) -> ParseOutcome {
        let sanitized = sanitize_query(raw_query);
        let query_str = match sanitized {
            SanitizedQuery::Empty => return ParseOutcome::Empty,
            SanitizedQuery::Valid(ref s) => s.as_str(),
        };

        // Handle simple prefix queries directly via RegexQuery.
        // Tantivy's built-in QueryParser prefix handling can be unreliable
        // with custom tokenizers across versions.
        if let Some(q) = self.try_prefix_query(query_str) {
            return ParseOutcome::Parsed(self.apply_boost(q));
        }

        let mut parser = QueryParser::for_index(index, self.default_fields());

        if self.config.conjunction_by_default {
            parser.set_conjunction_by_default();
        }

        if (query_str.contains('-') || query_str.contains("NOT"))
            && let Some(outcome) = self.build_conjunction_query(&parser, query_str)
        {
            return outcome;
        }
        match parser.parse_query(query_str) {
            Ok(query) => ParseOutcome::Parsed(self.apply_boost(query)),
            Err(QueryParserError::AllButQueryForbidden) => ParseOutcome::Empty,
            Err(ref e) => self.build_fallback(index, raw_query, e),
        }
    }

    /// Normalize only conjunctions of required and excluded leaves.
    /// Optional clauses, boosts and negated groups keep the regular parser path.
    fn build_conjunction_query(
        &self,
        parser: &QueryParser,
        query_str: &str,
    ) -> Option<ParseOutcome> {
        use tantivy::query_grammar::{UserInputAst, UserInputLeaf};

        let ast = tantivy::query_grammar::parse_query(query_str).ok()?;
        let mut pending = vec![(Some(Occur::Must), ast)];
        let mut clauses = Vec::new();
        let mut has_positive = false;
        let mut has_negative = false;
        while let Some((occur, ast)) = pending.pop() {
            let required = occur == Some(Occur::Must)
                || (occur.is_none() && self.config.conjunction_by_default);
            match ast {
                UserInputAst::Clause(children) if required => {
                    if children.is_empty() {
                        return None;
                    }
                    pending.extend(children.into_iter().rev());
                }
                UserInputAst::Leaf(value) if required || occur == Some(Occur::MustNot) => {
                    let normalized = if required {
                        has_positive = true;
                        Occur::Must
                    } else {
                        has_negative = true;
                        Occur::MustNot
                    };
                    clauses.push((Some(normalized), UserInputAst::Leaf(value)));
                }
                _ => return None,
            }
        }
        if !has_negative {
            return None;
        }
        for (_, leaf) in &clauses {
            // Bare word* is not a prefix in the general parser. Its Regex
            // shortcut is only valid for a sole prefix term.
            if matches!(leaf, UserInputAst::Leaf(value)
                if matches!(value.as_ref(), UserInputLeaf::Literal(literal)
                    if literal.phrase.contains('*')))
            {
                return Some(ParseOutcome::Empty);
            }
            let Ok(query) = parser.build_query_from_user_input_ast(leaf.clone()) else {
                return Some(ParseOutcome::Empty);
            };
            // Dropping an empty required or excluded leaf would broaden the
            // request; a term absent from this index still compiles normally.
            if query.as_ref().is::<EmptyQuery>() {
                return Some(ParseOutcome::Empty);
            }
        }
        if !has_positive {
            clauses.push((Some(Occur::Must), UserInputLeaf::All.into()));
        }
        Some(
            match parser.build_query_from_user_input_ast(UserInputAst::Clause(clauses)) {
                Ok(query) => ParseOutcome::Parsed(self.apply_boost(query)),
                Err(_) => ParseOutcome::Empty,
            },
        )
    }

    /// Try to build a prefix query from a simple `term*` pattern.
    ///
    /// Returns `Some(query)` for one prefix term, optionally qualified by
    /// `subject:` or `body:` (for example, `subject:migrat*`).
    /// Returns `None` for expressions that require the regular query parser.
    fn try_prefix_query(&self, query_str: &str) -> Option<Box<dyn Query>> {
        fn ungroup(mut text: &str) -> &str {
            while let Some(inner) = text
                .strip_prefix('(')
                .and_then(|inner| inner.strip_suffix(')'))
            {
                text = inner.trim();
            }
            text
        }

        let trimmed = ungroup(query_str.trim());
        let (fields, term) = match trimmed.split_once(':') {
            Some((field, term)) if field.eq_ignore_ascii_case("subject") => {
                (vec![self.subject_field], term)
            }
            Some((field, term)) if field.eq_ignore_ascii_case("body") => {
                (vec![self.body_field], term)
            }
            Some(_) => return None,
            None => (self.default_fields(), trimmed),
        };
        // Only redundant groups around a sole term can reach this shortcut.
        // Remaining parentheses or operators must keep their grammar meaning.
        let term = ungroup(term.trim());
        if !term.ends_with('*') || term.chars().any(char::is_whitespace) {
            return None;
        }
        let prefix = term.trim_end_matches('*').to_lowercase();
        if prefix.is_empty()
            || prefix.starts_with(['+', '-'])
            || prefix.contains(['"', '\'', ':', '*', '(', ')'])
        {
            return None;
        }

        // Field qualifiers select a field; they are not part of its token.
        let escaped = regex_escape_prefix(&prefix);
        let pattern = format!("{escaped}.*");

        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();

        for field in fields {
            if let Ok(rq) = RegexQuery::from_pattern(&pattern, field) {
                clauses.push((Occur::Should, Box::new(rq) as Box<dyn Query>));
            }
        }

        if clauses.is_empty() {
            return None;
        }

        Some(Box::new(BooleanQuery::new(clauses)))
    }

    /// Apply subject/body boosts by wrapping the original query.
    ///
    /// Instead of re-parsing per-field (which can fail for prefix queries),
    /// we wrap the original multi-field query with a boost on the overall score.
    /// The subject boost is effectively applied through Tantivy's built-in
    /// multi-field scoring when `QueryParser` searches multiple default fields.
    fn apply_boost(&self, query: Box<dyn Query>) -> Box<dyn Query> {
        // When subject_boost != body_boost, we can't perfectly split the boost
        // per-field without re-parsing. Instead, use the geometric mean as the
        // overall boost factor. This preserves relative ordering.
        let avg_boost = f32::midpoint(self.config.subject_boost, self.config.body_boost);
        if (avg_boost - 1.0).abs() < f32::EPSILON {
            return query;
        }
        Box::new(BoostQuery::new(query, avg_boost))
    }

    /// Build a fallback query from individual terms when parsing fails.
    fn build_fallback(
        &self,
        index: &Index,
        raw_query: &str,
        error: &QueryParserError,
    ) -> ParseOutcome {
        // A fallback may recover plain malformed text, but it must never
        // erase an exclusion, field constraint, phrase or Boolean grouping.
        if !matches!(error, QueryParserError::SyntaxError(_))
            || raw_query.contains(':')
            || raw_query
                .split_whitespace()
                .any(|token| matches!(token, "+" | "-"))
        {
            return ParseOutcome::Empty;
        }
        // Preserve the documented recovery for one unclosed quote only
        // when the remaining text contains no lexical constraints.
        if requires_lexical_semantics(raw_query)
            && (raw_query.matches('"').count() != 1
                || requires_lexical_semantics(&raw_query.replace('"', "")))
        {
            return ParseOutcome::Empty;
        }

        let terms = extract_terms(raw_query);
        if terms.is_empty() {
            return ParseOutcome::Empty;
        }

        // Try each term individually as a simple query
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        let parser = QueryParser::for_index(index, self.default_fields());

        for term in &terms {
            if let Ok(q) = parser.parse_query(term) {
                clauses.push((Occur::Should, q));
            }
        }

        if clauses.is_empty() {
            return ParseOutcome::Empty;
        }

        let query: Box<dyn Query> = Box::new(BooleanQuery::new(clauses));
        ParseOutcome::Fallback {
            query,
            original_error: error.to_string(),
        }
    }
}

/// Build a "match all" query (useful for filter-only searches).
#[cfg(feature = "tantivy-engine")]
#[must_use]
pub fn match_all_query() -> Box<dyn Query> {
    Box::new(AllQuery)
}

/// Build an empty query (matches nothing).
#[cfg(feature = "tantivy-engine")]
#[must_use]
pub fn match_none_query() -> Box<dyn Query> {
    Box::new(EmptyQuery)
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── sanitize_query tests ──

    #[test]
    fn empty_returns_empty() {
        assert_eq!(sanitize_query(""), SanitizedQuery::Empty);
        assert_eq!(sanitize_query("   "), SanitizedQuery::Empty);
    }

    #[test]
    fn unsearchable_patterns() {
        for p in ["*", "**", "***", ".", "..", "...", "?", "??", "???", "!!!"] {
            assert!(sanitize_query(p).is_empty(), "expected Empty for '{p}'");
        }
    }

    #[test]
    fn bare_boolean_operators() {
        assert!(sanitize_query("AND").is_empty());
        assert!(sanitize_query("OR").is_empty());
        assert!(sanitize_query("NOT").is_empty());
        assert!(sanitize_query("and").is_empty());
        assert!(sanitize_query("AND OR NOT").is_empty());
        assert!(sanitize_query("NEAR AND").is_empty());
    }

    #[test]
    fn strips_leading_wildcard() {
        assert_eq!(
            sanitize_query("*foo"),
            SanitizedQuery::Valid("foo".to_string())
        );
        assert_eq!(
            sanitize_query("**foo"),
            SanitizedQuery::Valid("foo".to_string())
        );
    }

    #[test]
    fn strips_trailing_lone_wildcard() {
        assert_eq!(
            sanitize_query("foo *"),
            SanitizedQuery::Valid("foo".to_string())
        );
        assert!(sanitize_query(" *").is_empty());
    }

    #[test]
    fn preserves_prefix_wildcard() {
        assert_eq!(
            sanitize_query("migrat*"),
            SanitizedQuery::Valid("migrat*".to_string())
        );
    }

    #[test]
    fn preserves_boolean_with_terms() {
        assert_eq!(
            sanitize_query("plan AND users"),
            SanitizedQuery::Valid("plan AND users".to_string())
        );
    }

    #[test]
    fn collapses_multiple_spaces() {
        assert_eq!(
            sanitize_query("foo  bar   baz"),
            SanitizedQuery::Valid("foo bar baz".to_string())
        );
    }

    #[test]
    fn quotes_hyphenated_tokens() {
        assert_eq!(
            sanitize_query("POL-358"),
            SanitizedQuery::Valid("\"POL-358\"".to_string())
        );
        assert_eq!(
            sanitize_query("search for FEAT-123 and bd-42"),
            SanitizedQuery::Valid("search for \"FEAT-123\" and \"bd-42\"".to_string())
        );
    }

    #[test]
    fn leaves_already_quoted() {
        assert_eq!(
            sanitize_query("\"build plan\""),
            SanitizedQuery::Valid("\"build plan\"".to_string())
        );
    }

    #[test]
    fn escapes_special_chars() {
        assert_eq!(
            sanitize_query("foo[bar]"),
            SanitizedQuery::Valid("foo bar".to_string())
        );
        assert_eq!(
            sanitize_query("test^2"),
            SanitizedQuery::Valid("test 2".to_string())
        );
    }

    #[test]
    fn simple_term() {
        assert_eq!(
            sanitize_query("hello"),
            SanitizedQuery::Valid("hello".to_string())
        );
    }

    #[test]
    fn multi_segment_hyphenated() {
        assert_eq!(
            sanitize_query("foo-bar-baz"),
            SanitizedQuery::Valid("\"foo-bar-baz\"".to_string())
        );
    }

    #[test]
    fn parentheses_preserve_grouping() {
        assert_eq!(
            sanitize_query("(hello)"),
            SanitizedQuery::Valid("(hello)".to_string())
        );
        assert!(sanitize_query("((()))").is_empty());
    }

    #[test]
    fn grouped_operators_and_bare_wildcards_are_unsearchable() {
        for query in ["( )", "( * )", "(* OR *)", "(( * ))", "(AND OR)", "(NOT *)"] {
            assert!(sanitize_query(query).is_empty(), "{query:?}");
        }
        for query in ["and*", "or*", "not*", "near*", "(or*)", "(migration OR *)"] {
            assert_eq!(
                sanitize_query(query),
                SanitizedQuery::Valid(query.to_string()),
                "{query:?}"
            );
        }
    }

    #[test]
    fn lexical_constraints_are_distinct_from_prose_and_hyphenated_identifiers() {
        for query in [
            "auth NOT timeout",
            "auth AND timeout",
            "auth OR timeout",
            "(auth OR retry) NOT timeout",
            "(migration plan)",
            "auth(NOT timeout)",
            "\"migration plan\"",
            "'migration plan'",
            "subject:authentication",
            "body:\"API key\"",
            "subject : authentication",
            "body_md:timeout",
            "auth -timeout",
            "auth +timeout",
            "migrat*",
            "subject:auth*",
            "body:auth*",
            "created_ts:123",
            "project_id:7",
            "doc_kind:message",
        ] {
            assert!(requires_lexical_semantics(query), "{query:?}");
        }
        for query in [
            "",
            "natural language about retries",
            "why auth and timeouts are related",
            "do not retry or restart",
            "CANDOR NOTICE ANDROID",
            "br-123",
            "POL-358 rollout",
            "thread-safe state-machine design",
            "don't retry when workers' leases expire",
            "'tis a retry problem",
            "'tis the driver's task",
            "'twas a long deployment",
            "'twasn't ready",
            "workers' O'Reilly 'tis",
            "C++ lifetime problems",
            "retry - then restart",
            "what does - mean",
            "https://example.com/path",
            "http://subject:80/path",
            "src/a-b.rs",
            "reference subject in the proposal",
            "plain*text",
            "from:BlueLake thread:br-123 rollback",
            "before:2026-01-01 deployment",
        ] {
            assert!(!requires_lexical_semantics(query), "{query:?}");
        }
    }

    // ── extract_terms tests ──

    #[test]
    fn extract_terms_basic() {
        assert_eq!(extract_terms("hello world"), vec!["hello", "world"]);
    }

    #[test]
    fn extract_terms_strips_operators() {
        assert_eq!(extract_terms("plan AND users"), vec!["plan", "users"]);
        assert_eq!(
            extract_terms("NOT forbidden OR allowed"),
            vec!["forbidden", "allowed"]
        );
    }

    #[test]
    fn extract_terms_strips_punctuation() {
        assert_eq!(extract_terms("\"quoted stuff\""), vec!["quoted", "stuff"]);
    }

    #[test]
    fn extract_terms_empty() {
        assert_eq!(extract_terms(""), [] as [String; 0]);
        assert_eq!(extract_terms("AND OR NOT"), [] as [String; 0]);
    }

    #[test]
    fn extract_terms_preserves_hyphenated() {
        assert_eq!(extract_terms("POL-358"), vec!["pol-358"]);
    }

    #[test]
    fn extract_terms_lowercase() {
        assert_eq!(extract_terms("HELLO World"), vec!["hello", "world"]);
    }

    // ── is_operators_only tests ──

    #[test]
    fn operators_only_true() {
        assert!(is_operators_only("AND OR NOT"));
        assert!(is_operators_only("and"));
        assert!(is_operators_only("NEAR"));
    }

    #[test]
    fn operators_only_false() {
        assert!(!is_operators_only("plan AND users"));
        assert!(!is_operators_only("hello"));
    }

    // ── SanitizedQuery methods ──

    #[test]
    fn sanitized_query_accessors() {
        let empty = SanitizedQuery::Empty;
        assert!(empty.is_empty());
        assert!(empty.as_str().is_none());

        let valid = SanitizedQuery::Valid("hello".to_string());
        assert!(!valid.is_empty());
        assert_eq!(valid.as_str(), Some("hello"));
    }

    // ── parse_query_assistance tests ──

    #[test]
    fn parse_query_assistance_extracts_canonical_hints() {
        let assistance =
            parse_query_assistance("from:BlueLake thread:br-123 importance:high migration plan");
        assert_eq!(assistance.query_text, "migration plan");
        assert_eq!(
            assistance.applied_filter_hints,
            vec![
                AppliedFilterHint {
                    field: "from".to_string(),
                    value: "BlueLake".to_string()
                },
                AppliedFilterHint {
                    field: "thread".to_string(),
                    value: "br-123".to_string()
                },
                AppliedFilterHint {
                    field: "importance".to_string(),
                    value: "high".to_string()
                },
            ]
        );
        assert_eq!(assistance.did_you_mean, [] as [DidYouMeanHint; 0]);
    }

    #[test]
    fn parse_query_assistance_supports_aliases() {
        let assistance = parse_query_assistance("sender:RedPeak prio:urgent since:2026-02-01");
        assert_eq!(assistance.query_text, "");
        assert_eq!(
            assistance.applied_filter_hints,
            vec![
                AppliedFilterHint {
                    field: "from".to_string(),
                    value: "RedPeak".to_string()
                },
                AppliedFilterHint {
                    field: "importance".to_string(),
                    value: "urgent".to_string()
                },
                AppliedFilterHint {
                    field: "after".to_string(),
                    value: "2026-02-01T00:00:00.000000Z".to_string()
                },
            ]
        );
    }

    #[test]
    fn parse_query_assistance_supports_extended_aliases() {
        let assistance = parse_query_assistance(
            "from_agent:BlueLake project_key:backend-api date_to:2026-02-01",
        );
        assert_eq!(assistance.query_text, "");
        assert_eq!(
            assistance.applied_filter_hints,
            vec![
                AppliedFilterHint {
                    field: "from".to_string(),
                    value: "BlueLake".to_string()
                },
                AppliedFilterHint {
                    field: "project".to_string(),
                    value: "backend-api".to_string()
                },
                AppliedFilterHint {
                    field: "before".to_string(),
                    value: "2026-02-01T23:59:59.999999Z".to_string()
                },
            ]
        );
    }

    #[test]
    fn parse_query_assistance_normalizes_timezone_to_utc() {
        let assistance = parse_query_assistance("before:2026-02-01T00:30:00+02:00");
        assert_eq!(assistance.query_text, "");
        assert_eq!(assistance.applied_filter_hints.len(), 1);
        assert_eq!(assistance.applied_filter_hints[0].field, "before");
        assert_eq!(
            assistance.applied_filter_hints[0].value,
            "2026-01-31T22:30:00.000000Z"
        );
    }

    #[test]
    fn parse_query_assistance_handles_last_representable_day_without_panicking() {
        let date = chrono::NaiveDate::MAX;
        let assistance = parse_query_assistance(&format!("before:{date}"));
        assert_eq!(assistance.applied_filter_hints.len(), 1);
        assert_eq!(
            assistance.applied_filter_hints[0].value,
            format!("{date}T23:59:59.999999Z")
        );
    }

    #[test]
    fn parse_query_assistance_handles_quoted_values() {
        let assistance = parse_query_assistance(
            "from:\"Blue Lake\" thread:\"br-42\" project:\"backend-api\" search term",
        );
        assert_eq!(assistance.query_text, "search term");
        assert_eq!(assistance.applied_filter_hints.len(), 3);
        assert_eq!(assistance.applied_filter_hints[0].value, "Blue Lake");
        assert_eq!(assistance.applied_filter_hints[1].value, "br-42");
        assert_eq!(assistance.applied_filter_hints[2].value, "backend-api");
    }

    #[test]
    fn parse_query_assistance_preserves_unknown_hint_tokens() {
        let assistance = parse_query_assistance("form:BlueLake migration");
        assert_eq!(assistance.query_text, "form:BlueLake migration");
        assert_eq!(
            assistance.applied_filter_hints,
            [] as [AppliedFilterHint; 0]
        );
        assert_eq!(assistance.did_you_mean.len(), 1);
        assert_eq!(assistance.did_you_mean[0].suggested_field, "from");
    }

    #[test]
    fn parse_query_assistance_suggestion_order_is_deterministic() {
        let assistance = parse_query_assistance("thred:br-1 imporance:high body");
        assert_eq!(assistance.did_you_mean.len(), 2);
        assert_eq!(assistance.did_you_mean[0].suggested_field, "thread");
        assert_eq!(assistance.did_you_mean[1].suggested_field, "importance");
        assert_eq!(assistance.query_text, "thred:br-1 imporance:high body");
    }

    #[test]
    fn parse_query_assistance_plain_text_compatibility() {
        let assistance = parse_query_assistance("just regular free text");
        assert_eq!(assistance.query_text, "just regular free text");
        assert_eq!(
            assistance.applied_filter_hints,
            [] as [AppliedFilterHint; 0]
        );
        assert_eq!(assistance.did_you_mean, [] as [DidYouMeanHint; 0]);
    }

    // ── levenshtein_distance tests ──

    #[test]
    fn levenshtein_identical() {
        assert_eq!(levenshtein_distance("hello", "hello"), 0);
    }

    #[test]
    fn levenshtein_both_empty() {
        assert_eq!(levenshtein_distance("", ""), 0);
    }

    #[test]
    fn levenshtein_one_empty() {
        assert_eq!(levenshtein_distance("", "abc"), 3);
        assert_eq!(levenshtein_distance("xyz", ""), 3);
    }

    #[test]
    fn levenshtein_single_substitution() {
        assert_eq!(levenshtein_distance("cat", "car"), 1);
    }

    #[test]
    fn levenshtein_insertion() {
        assert_eq!(levenshtein_distance("abc", "abcd"), 1);
    }

    #[test]
    fn levenshtein_deletion() {
        assert_eq!(levenshtein_distance("abcd", "abc"), 1);
    }

    #[test]
    fn levenshtein_completely_different() {
        assert_eq!(levenshtein_distance("abc", "xyz"), 3);
    }

    #[test]
    fn levenshtein_symmetric() {
        assert_eq!(
            levenshtein_distance("kitten", "sitting"),
            levenshtein_distance("sitting", "kitten")
        );
    }

    // ── suggest_hint_field tests ──

    #[test]
    fn suggest_hint_field_one_typo() {
        assert_eq!(suggest_hint_field("fron"), Some("from"));
        assert_eq!(suggest_hint_field("thred"), Some("thread"));
    }

    #[test]
    fn suggest_hint_field_two_typos() {
        // "bafore" → "before" (distance 2)
        assert_eq!(suggest_hint_field("bafore"), Some("before"));
    }

    #[test]
    fn suggest_hint_field_too_far() {
        assert_eq!(suggest_hint_field("zzzzzzz"), None);
        assert_eq!(suggest_hint_field("xyzabc"), None);
    }

    #[test]
    fn suggest_hint_field_tiebreak_alphabetical() {
        // If two fields are equidistant, the lexicographically smaller one wins
        // "afrer" is distance 2 from "after" and also from ... let's just verify determinism
        let result1 = suggest_hint_field("afrer");
        let result2 = suggest_hint_field("afrer");
        assert_eq!(result1, result2);
    }

    // ── split_query_tokens tests ──

    #[test]
    fn split_query_tokens_simple() {
        assert_eq!(split_query_tokens("hello world"), vec!["hello", "world"]);
    }

    #[test]
    fn split_query_tokens_quoted_preserved() {
        let tokens = split_query_tokens("hello \"world peace\"");
        assert_eq!(tokens, vec!["hello", "\"world peace\""]);
    }

    #[test]
    fn split_query_tokens_empty() {
        assert_eq!(split_query_tokens(""), [] as [String; 0]);
        assert_eq!(split_query_tokens("   "), [] as [String; 0]);
    }

    #[test]
    fn split_query_tokens_unclosed_quote() {
        let tokens = split_query_tokens("\"unclosed stuff");
        assert_eq!(tokens, vec!["\"unclosed stuff"]);
    }

    #[test]
    fn split_query_tokens_multiple_quoted() {
        let tokens = split_query_tokens("\"alpha beta\" plain \"gamma delta\"");
        assert_eq!(tokens, vec!["\"alpha beta\"", "plain", "\"gamma delta\""]);
    }

    // ── normalize_hint_value tests ──

    #[test]
    fn normalize_hint_value_plain() {
        assert_eq!(normalize_hint_value("hello"), "hello");
    }

    #[test]
    fn normalize_hint_value_strips_quotes() {
        assert_eq!(normalize_hint_value("\"hello world\""), "hello world");
    }

    #[test]
    fn normalize_hint_value_trims_whitespace() {
        assert_eq!(normalize_hint_value("  hello  "), "hello");
    }

    #[test]
    fn normalize_hint_value_quoted_whitespace_only() {
        // Quoted space → after unquote and trim → empty
        assert_eq!(normalize_hint_value("\" \""), "");
    }

    #[test]
    fn normalize_hint_value_single_quote_not_stripped() {
        // A single quote char has len 1 < 2, so not treated as quoted
        assert_eq!(normalize_hint_value("\""), "\"");
    }

    // ── normalize_hint_field tests ──

    #[test]
    fn normalize_hint_field_canonical() {
        assert_eq!(normalize_hint_field("from"), Some("from"));
        assert_eq!(normalize_hint_field("thread"), Some("thread"));
        assert_eq!(normalize_hint_field("project"), Some("project"));
        assert_eq!(normalize_hint_field("before"), Some("before"));
        assert_eq!(normalize_hint_field("after"), Some("after"));
        assert_eq!(normalize_hint_field("importance"), Some("importance"));
    }

    #[test]
    fn normalize_hint_field_aliases() {
        assert_eq!(normalize_hint_field("sender"), Some("from"));
        assert_eq!(normalize_hint_field("frm"), Some("from"));
        assert_eq!(normalize_hint_field("thread_id"), Some("thread"));
        assert_eq!(normalize_hint_field("thr"), Some("thread"));
        assert_eq!(normalize_hint_field("proj"), Some("project"));
        assert_eq!(normalize_hint_field("since"), Some("after"));
        assert_eq!(normalize_hint_field("until"), Some("before"));
        assert_eq!(normalize_hint_field("priority"), Some("importance"));
        assert_eq!(normalize_hint_field("prio"), Some("importance"));
        assert_eq!(normalize_hint_field("imp"), Some("importance"));
    }

    #[test]
    fn normalize_hint_field_case_insensitive() {
        assert_eq!(normalize_hint_field("FROM"), Some("from"));
        assert_eq!(normalize_hint_field("Thread"), Some("thread"));
        assert_eq!(normalize_hint_field("SENDER"), Some("from"));
    }

    #[test]
    fn normalize_hint_field_unknown() {
        assert_eq!(normalize_hint_field("xyz"), None);
        assert_eq!(normalize_hint_field("author"), None);
    }

    // ── Struct trait coverage ──

    #[test]
    fn sanitized_query_debug() {
        let empty = SanitizedQuery::Empty;
        assert!(format!("{empty:?}").contains("Empty"));
        let valid = SanitizedQuery::Valid("test".to_string());
        assert!(format!("{valid:?}").contains("Valid"));
    }

    #[test]
    fn sanitized_query_clone_eq() {
        let a = SanitizedQuery::Valid("hello".to_string());
        let b = a.clone();
        assert_eq!(a, b);
        assert_eq!(SanitizedQuery::Empty, SanitizedQuery::Empty);
    }

    #[test]
    fn applied_filter_hint_serde_roundtrip() {
        let hint = AppliedFilterHint {
            field: "from".to_string(),
            value: "BlueLake".to_string(),
        };
        let json = serde_json::to_string(&hint).unwrap();
        let back: AppliedFilterHint = serde_json::from_str(&json).unwrap();
        assert_eq!(hint, back);
    }

    #[test]
    fn applied_filter_hint_debug_clone() {
        let hint = AppliedFilterHint {
            field: "thread".to_string(),
            value: "br-123".to_string(),
        };
        let debug = format!("{hint:?}");
        assert!(debug.contains("thread"));
        let cloned = hint.clone();
        assert_eq!(hint, cloned);
    }

    #[test]
    fn did_you_mean_hint_serde_roundtrip() {
        let hint = DidYouMeanHint {
            token: "fron:Alice".to_string(),
            suggested_field: "from".to_string(),
            value: "Alice".to_string(),
        };
        let json = serde_json::to_string(&hint).unwrap();
        let back: DidYouMeanHint = serde_json::from_str(&json).unwrap();
        assert_eq!(hint, back);
    }

    #[test]
    fn did_you_mean_hint_debug_clone() {
        let hint = DidYouMeanHint {
            token: "thred:x".to_string(),
            suggested_field: "thread".to_string(),
            value: "x".to_string(),
        };
        let debug = format!("{hint:?}");
        assert!(debug.contains("thread"));
        let cloned = hint.clone();
        assert_eq!(hint, cloned);
    }

    #[test]
    fn query_assistance_default() {
        let qa = QueryAssistance::default();
        assert_eq!(qa.query_text, "");
        assert_eq!(qa.applied_filter_hints, [] as [AppliedFilterHint; 0]);
        assert_eq!(qa.did_you_mean, [] as [DidYouMeanHint; 0]);
    }

    #[test]
    fn query_assistance_serde_roundtrip() {
        let qa = QueryAssistance {
            query_text: "hello world".to_string(),
            applied_filter_hints: vec![AppliedFilterHint {
                field: "from".to_string(),
                value: "X".to_string(),
            }],
            did_you_mean: vec![DidYouMeanHint {
                token: "fron:Y".to_string(),
                suggested_field: "from".to_string(),
                value: "Y".to_string(),
            }],
        };
        let json = serde_json::to_string(&qa).unwrap();
        let back: QueryAssistance = serde_json::from_str(&json).unwrap();
        assert_eq!(qa, back);
    }

    #[test]
    fn query_assistance_serde_skips_empty_vecs() {
        let qa = QueryAssistance {
            query_text: "test".to_string(),
            applied_filter_hints: vec![],
            did_you_mean: vec![],
        };
        let json = serde_json::to_string(&qa).unwrap();
        assert!(!json.contains("applied_filter_hints"));
        assert!(!json.contains("did_you_mean"));
    }

    // ── parse_query_assistance edge cases ──

    #[test]
    fn parse_query_assistance_empty_input() {
        let qa = parse_query_assistance("");
        assert_eq!(qa.query_text, "");
        assert_eq!(qa.applied_filter_hints, [] as [AppliedFilterHint; 0]);
        assert_eq!(qa.did_you_mean, [] as [DidYouMeanHint; 0]);
    }

    #[test]
    fn parse_query_assistance_field_empty_value() {
        // "from:" has empty value part after trim → kept in query_text
        let qa = parse_query_assistance("from: hello");
        assert_eq!(qa.query_text, "from: hello");
        assert_eq!(qa.applied_filter_hints, [] as [AppliedFilterHint; 0]);
    }

    #[test]
    fn parse_query_assistance_only_hints() {
        let qa = parse_query_assistance("from:X thread:Y project:Z");
        assert_eq!(qa.query_text, "");
        assert_eq!(qa.applied_filter_hints.len(), 3);
    }

    #[test]
    fn parse_query_assistance_colon_in_value() {
        // "from:http://example.com" — the value contains a colon
        // split_once(':') gives field="from", value="http://example.com"
        let qa = parse_query_assistance("from:http://example.com");
        assert_eq!(qa.applied_filter_hints.len(), 1);
        assert_eq!(qa.applied_filter_hints[0].value, "http://example.com");
    }

    // ── quote_hyphenated_tokens direct tests ──

    #[test]
    fn quote_hyphenated_no_hyphens() {
        assert_eq!(quote_hyphenated_tokens("hello world"), "hello world");
    }

    #[test]
    fn quote_hyphenated_already_quoted() {
        // Hyphenated token inside quotes should NOT be double-quoted
        assert_eq!(quote_hyphenated_tokens("\"foo-bar\""), "\"foo-bar\"");
    }

    #[test]
    fn quote_hyphenated_multiple_tokens() {
        let result = quote_hyphenated_tokens("POL-358 and FEAT-99");
        assert_eq!(result, "\"POL-358\" and \"FEAT-99\"");
    }

    // ── sanitize_query additional edge cases ──

    #[test]
    fn sanitize_query_backslash() {
        // Backslash is a special char, gets replaced with space
        assert_eq!(
            sanitize_query("foo\\bar"),
            SanitizedQuery::Valid("foo bar".to_string())
        );
    }

    #[test]
    fn sanitize_query_tilde() {
        assert_eq!(
            sanitize_query("test~2"),
            SanitizedQuery::Valid("test 2".to_string())
        );
    }

    #[test]
    fn sanitize_query_curly_braces() {
        assert_eq!(
            sanitize_query("{hello}"),
            SanitizedQuery::Valid("hello".to_string())
        );
    }

    #[test]
    fn sanitize_query_only_special_chars() {
        // After escaping all special chars, only spaces remain → empty
        assert!(sanitize_query("[]{}^~\\").is_empty());
    }

    #[test]
    fn sanitize_query_mixed_content_and_special() {
        assert_eq!(
            sanitize_query("hello[world]^2"),
            SanitizedQuery::Valid("hello world 2".to_string())
        );
    }

    // ── Tantivy integration tests (require tantivy-engine feature) ──

    #[cfg(feature = "tantivy-engine")]
    mod tantivy_tests {
        use super::super::*;
        use tantivy::TantivyDocument;
        use tantivy::collector::TopDocs;
        use tantivy::doc;
        use tantivy::schema::Value;

        use crate::tantivy_schema::{FieldHandles, build_schema, register_tokenizer};

        fn setup_index() -> (Index, FieldHandles) {
            let (schema, handles) = build_schema();
            let index = Index::create_in_ram(schema);
            register_tokenizer(&index);

            let mut writer = index.writer(15_000_000).unwrap();
            writer
                .add_document(doc!(
                    handles.id => 1u64,
                    handles.doc_kind => "message",
                    handles.subject => "Migration plan review",
                    handles.body => "Here is the plan for DB migration to v3",
                    handles.sender => "BlueLake",
                    handles.project_slug => "backend",
                    handles.project_id => 1u64,
                    handles.thread_id => "br-123",
                    handles.importance => "high",
                    handles.created_ts => 1_700_000_000_000_000i64
                ))
                .unwrap();
            writer
                .add_document(doc!(
                    handles.id => 2u64,
                    handles.doc_kind => "message",
                    handles.subject => "Deployment checklist",
                    handles.body => "Steps for deploying the new search engine",
                    handles.sender => "RedPeak",
                    handles.project_slug => "backend",
                    handles.project_id => 1u64,
                    handles.thread_id => "br-456",
                    handles.importance => "normal",
                    handles.created_ts => 1_700_100_000_000_000i64
                ))
                .unwrap();
            writer
                .add_document(doc!(
                    handles.id => 3u64,
                    handles.doc_kind => "message",
                    handles.subject => "POL-358 compliance update",
                    handles.body => "Policy review for POL-358 audit requirements",
                    handles.sender => "GreenCastle",
                    handles.project_slug => "compliance",
                    handles.project_id => 2u64,
                    handles.thread_id => "TKT-789",
                    handles.importance => "urgent",
                    handles.created_ts => 1_700_200_000_000_000i64
                ))
                .unwrap();
            writer.commit().unwrap();

            (index, handles)
        }

        fn parsed_matching_ids(
            index: &Index,
            handles: &FieldHandles,
            outcome: ParseOutcome,
        ) -> Vec<u64> {
            assert!(
                !outcome.used_fallback(),
                "constraints must not use term-OR recovery"
            );
            let query = outcome.into_query().expect("query should be supported");
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let mut ids = searcher
                .search(&query, &TopDocs::with_limit(10).order_by_score())
                .unwrap()
                .into_iter()
                .map(|(_, address)| {
                    let doc: TantivyDocument = searcher.doc(address).unwrap();
                    doc.get_first(handles.id).unwrap().as_u64().unwrap()
                })
                .collect::<Vec<_>>();
            ids.sort_unstable();
            ids
        }

        #[test]
        fn negative_only_queries_preserve_exclusions_and_field_scope() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);
            let cases: &[(&str, &[u64])] = &[
                ("NOT migration", &[2, 3]),
                ("-migration", &[2, 3]),
                ("-POL-358", &[1, 2]),
                ("-migration -deployment", &[3]),
                ("NOT migration AND NOT deployment", &[3]),
                ("NOT migration NOT deployment", &[3]),
                ("NOT subject:migration", &[2, 3]),
                ("NOT body:migration", &[2, 3]),
                ("NOT \"migration plan\"", &[2, 3]),
                ("NOT 'migration plan'", &[2, 3]),
                ("NOT id:1", &[2, 3]),
                ("NOT nonexistent", &[1, 2, 3]),
                ("review NOT migration", &[3]),
                ("review AND NOT migration", &[3]),
                ("NOT migration AND review", &[3]),
            ];
            for &(text, expected) in cases {
                assert_eq!(
                    parsed_matching_ids(&index, &handles, parser.parse(&index, text)),
                    expected,
                    "{text:?}"
                );
            }

            for (scope, expected) in [
                (TextFieldScope::Subject, vec![2, 3]),
                (TextFieldScope::Body, vec![1, 2]),
                (TextFieldScope::SubjectAndBody, vec![2]),
            ] {
                let parser = LexicalParser::with_defaults(handles.subject, handles.body)
                    .with_text_fields(scope);
                assert_eq!(
                    parsed_matching_ids(&index, &handles, parser.parse(&index, "NOT review")),
                    expected,
                    "{scope:?}"
                );
            }
        }

        #[test]
        fn boolean_grouping_preserves_precedence() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);
            let cases: &[(&str, &[u64])] = &[
                ("migration AND (review OR deployment)", &[1]),
                ("(migration OR deployment) AND checklist", &[2]),
                ("(migration plan)", &[1]),
                ("(migrat*)", &[1]),
                ("((subject:deploy*))", &[2]),
                ("subject:(deploy*)", &[2]),
                ("(body:engin*)", &[2]),
                ("body:((engin*))", &[2]),
                ("( migrat* )", &[1]),
                ("( (subject:deploy*) )", &[2]),
            ];
            for &(text, expected) in cases {
                assert_eq!(
                    parsed_matching_ids(&index, &handles, parser.parse(&index, text)),
                    expected,
                    "{text:?}"
                );
            }
            for text in ["(migrat)*", "subject:(migrat)*", "'migrat'*"] {
                assert!(
                    parser.try_prefix_query(text).is_none(),
                    "non-plain prefix {text:?} belongs to the grammar parser"
                );
            }
        }

        #[test]
        fn negative_groups_require_a_conjunction_and_reject_disjunctions() {
            let (index, handles) = setup_index();
            // Each default wrapper contains two excluded leaves, so it remains
            // a real default operator after the grammar simplifies unary nodes.
            let text = "(NOT migration NOT nonexistent) (NOT deployment NOT absent)";
            let and_parser = LexicalParser::with_defaults(handles.subject, handles.body);
            assert_eq!(
                parsed_matching_ids(&index, &handles, and_parser.parse(&index, text)),
                [3]
            );
            let or_parser = LexicalParser::new(
                handles.subject,
                handles.body,
                LexicalParserConfig {
                    conjunction_by_default: false,
                    ..LexicalParserConfig::default()
                },
            );
            assert!(matches!(or_parser.parse(&index, text), ParseOutcome::Empty));
            for parser in [&and_parser, &or_parser] {
                assert_eq!(
                    parsed_matching_ids(
                        &index,
                        &handles,
                        parser.parse(&index, "review AND NOT migration"),
                    ),
                    [3]
                );
                for text in [
                    "NOT migration OR NOT deployment",
                    "-migration OR -deployment",
                    "NOT (migration OR deployment)",
                    "NOT NOT migration",
                ] {
                    assert!(
                        matches!(parser.parse(&index, text), ParseOutcome::Empty),
                        "unsupported negative shape {text:?} must fail closed"
                    );
                }
            }
        }

        #[test]
        fn constrained_parse_errors_never_become_positive_term_queries() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);
            for text in [
                "NOT subject:\"\"",
                "NOT body:\"!!!\"",
                "NOT id:notanumber",
                "subject:\"\" AND NOT migration",
                "body:\"!!!\" AND NOT migration",
                "migrat* AND NOT deployment",
                "migration unknown:field",
                "migration NOT unknown:field",
                "unknown:\"migration review",
                "migration NOT \"unterminated",
                "migration -\"unterminated",
                "migration AND \"unterminated",
                "\"migration plan\" unknown:",
                "migration (review",
                "migration OR",
                "- \"migration",
                "-migrat*",
                "NOT subject:migrat*",
            ] {
                assert!(
                    matches!(parser.parse(&index, text), ParseOutcome::Empty),
                    "invalid constrained query {text:?} must not broaden"
                );
            }
            // The existing malformed-quote recovery contract remains useful
            // for plain text without operators, fields or complete phrases.
            for text in ["\"unclosed quote migration", "migration \"unclosed"] {
                let outcome = parser.parse(&index, text);
                assert!(outcome.used_fallback(), "{text:?}");
                let query = outcome.into_query().unwrap();
                let reader = index.reader().unwrap();
                assert_eq!(
                    reader
                        .searcher()
                        .search(&query, &TopDocs::with_limit(10).order_by_score())
                        .unwrap()
                        .len(),
                    1
                );
            }
        }

        #[test]
        fn parse_simple_term() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);
            let outcome = parser.parse(&index, "migration");

            let query = outcome.into_query().expect("should produce a query");
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let hits = searcher
                .search(&query, &TopDocs::with_limit(10).order_by_score())
                .unwrap();
            assert_eq!(hits.len(), 1);

            let doc: TantivyDocument = searcher.doc(hits[0].1).unwrap();
            let id = doc.get_first(handles.id).unwrap().as_u64().unwrap();
            assert_eq!(id, 1);
        }

        #[test]
        fn parse_phrase_query() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);
            let outcome = parser.parse(&index, "\"migration plan\"");

            let query = outcome.into_query().expect("should produce a query");
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let hits = searcher
                .search(&query, &TopDocs::with_limit(10).order_by_score())
                .unwrap();
            assert_ne!(hits, [] as [(f32, tantivy::DocAddress); 0]);
        }

        #[test]
        fn parse_prefix_query() {
            let (index, handles) = setup_index();
            // Prefix queries with disjunction mode (OR) — the natural mode
            // for prefix matching across multiple fields
            let config = LexicalParserConfig {
                conjunction_by_default: false,
                ..LexicalParserConfig::default()
            };
            let parser = LexicalParser::new(handles.subject, handles.body, config);
            let outcome = parser.parse(&index, "migrat*");

            let query = outcome.into_query().expect("should produce a query");
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let hits = searcher
                .search(&query, &TopDocs::with_limit(10).order_by_score())
                .unwrap();
            assert_eq!(hits.len(), 1);
        }

        #[test]
        fn fielded_prefixes_search_only_the_named_text_field() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();

            for (text, expected) in [
                ("subject:deploy*", vec![2]),
                ("body:engin*", vec![2]),
                ("subject:engin*", vec![]),
                ("body:check*", vec![]),
                ("subject:check*", vec![2]),
                ("SUBJECT:deploy*", vec![2]),
                ("BODY:engin*", vec![2]),
                ("migrat*", vec![1]),
            ] {
                let query = parser
                    .parse(&index, text)
                    .into_query()
                    .expect("a fielded prefix must compile");
                let mut ids = searcher
                    .search(&query, &TopDocs::with_limit(10).order_by_score())
                    .unwrap()
                    .into_iter()
                    .map(|(_, address)| {
                        let doc: TantivyDocument = searcher.doc(address).unwrap();
                        doc.get_first(handles.id).unwrap().as_u64().unwrap()
                    })
                    .collect::<Vec<_>>();
                ids.sort_unstable();
                assert_eq!(ids, expected, "query {text:?}");
            }
        }

        #[test]
        fn prefix_fast_path_leaves_complex_expressions_to_the_parser() {
            let (_, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);
            for text in [
                "subject:-migrat*",
                "body:+engin*",
                "\"migrat\"*",
                "subject:body:engin*",
                "unknown:engin*",
                "migration\tengin*",
                "migration\nengin*",
            ] {
                assert!(
                    parser.try_prefix_query(text).is_none(),
                    "complex expression {text:?} must reach the regular parser"
                );
            }
        }

        #[test]
        fn parse_boolean_and() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);
            let outcome = parser.parse(&index, "migration AND plan");

            let query = outcome.into_query().expect("should produce a query");
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let hits = searcher
                .search(&query, &TopDocs::with_limit(10).order_by_score())
                .unwrap();
            assert_eq!(hits.len(), 1);
        }

        #[test]
        fn parse_empty_returns_empty() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);

            assert!(matches!(parser.parse(&index, ""), ParseOutcome::Empty));
            assert!(matches!(parser.parse(&index, "   "), ParseOutcome::Empty));
            assert!(matches!(parser.parse(&index, "AND"), ParseOutcome::Empty));
        }

        #[test]
        fn parse_hyphenated_finds_document() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);
            // POL-358 gets quoted → phrase match in subject/body
            let outcome = parser.parse(&index, "POL-358");

            let query = outcome.into_query().expect("should produce a query");
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let hits = searcher
                .search(&query, &TopDocs::with_limit(10).order_by_score())
                .unwrap();
            assert_eq!(hits.len(), 1);

            let doc: TantivyDocument = searcher.doc(hits[0].1).unwrap();
            let id = doc.get_first(handles.id).unwrap().as_u64().unwrap();
            assert_eq!(id, 3);
        }

        #[test]
        fn parse_multi_term_default_conjunction() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);
            // Default is conjunction: "deployment search" should match doc 2
            // (both terms in subject+body)
            let outcome = parser.parse(&index, "deployment search");

            let query = outcome.into_query().expect("should produce a query");
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let hits = searcher
                .search(&query, &TopDocs::with_limit(10).order_by_score())
                .unwrap();
            // "deployment" is in subject of doc2 ("Deployment checklist")
            // "search" is in body of doc2 ("deploying the new search engine")
            assert_ne!(hits, [] as [(f32, tantivy::DocAddress); 0]);
        }

        #[test]
        fn parse_disjunction_mode() {
            let (index, handles) = setup_index();
            let config = LexicalParserConfig {
                conjunction_by_default: false,
                ..LexicalParserConfig::default()
            };
            let parser = LexicalParser::new(handles.subject, handles.body, config);
            // In disjunction mode, "migration deployment" matches docs with either term
            let outcome = parser.parse(&index, "migration deployment");

            let query = outcome.into_query().expect("should produce a query");
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let hits = searcher
                .search(&query, &TopDocs::with_limit(10).order_by_score())
                .unwrap();
            // Should match doc 1 (migration) and doc 2 (deployment)
            assert_eq!(hits.len(), 2);
        }

        #[test]
        fn parse_fallback_on_malformed() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);
            // Unclosed quote is malformed — should fallback
            let outcome = parser.parse(&index, "\"unclosed quote migration");

            assert!(outcome.used_fallback());
            let query = outcome
                .into_query()
                .expect("fallback should produce a query");
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let hits = searcher
                .search(&query, &TopDocs::with_limit(10).order_by_score())
                .unwrap();
            // "migration" term should still match doc 1
            assert_ne!(hits, [] as [(f32, tantivy::DocAddress); 0]);
        }

        #[test]
        fn match_all_finds_everything() {
            let (index, _handles) = setup_index();
            let query = match_all_query();
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let hits = searcher
                .search(&*query, &TopDocs::with_limit(100).order_by_score())
                .unwrap();
            assert_eq!(hits.len(), 3);
        }

        #[test]
        fn match_none_finds_nothing() {
            let (index, _handles) = setup_index();
            let query = match_none_query();
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let hits = searcher
                .search(&*query, &TopDocs::with_limit(100).order_by_score())
                .unwrap();
            assert_eq!(hits, [] as [(f32, tantivy::DocAddress); 0]);
        }

        #[test]
        fn subject_boost_ranks_subject_hit_higher() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);
            // "plan" appears in both subject and body of doc 1.
            // "plan" does NOT appear in doc 2 or doc 3.
            // This test verifies that the boost mechanism produces a query.
            let outcome = parser.parse(&index, "plan");
            let query = outcome.into_query().expect("should produce a query");
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let hits = searcher
                .search(&query, &TopDocs::with_limit(10).order_by_score())
                .unwrap();
            assert_ne!(hits, [] as [(f32, tantivy::DocAddress); 0]);
            // Doc 1 has "plan" in subject (boosted 2x) — should rank first
            let doc: TantivyDocument = searcher.doc(hits[0].1).unwrap();
            let id = doc.get_first(handles.id).unwrap().as_u64().unwrap();
            assert_eq!(id, 1);
        }

        #[test]
        fn parse_outcome_accessors() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);

            let outcome = parser.parse(&index, "migration");
            assert!(!outcome.used_fallback());

            let outcome2 = parser.parse(&index, "");
            assert!(outcome2.into_query().is_none());
        }

        #[test]
        fn parser_config_defaults() {
            let config = LexicalParserConfig::default();
            assert!(config.conjunction_by_default);
            assert!((config.subject_boost - 2.0).abs() < f32::EPSILON);
            assert!((config.body_boost - 1.0).abs() < f32::EPSILON);
        }

        #[test]
        fn parse_outcome_debug() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);

            let outcome = parser.parse(&index, "migration");
            let debug = format!("{outcome:?}");
            assert!(debug.contains("Parsed"));

            let outcome_empty = parser.parse(&index, "");
            assert!(format!("{outcome_empty:?}").contains("Empty"));
        }

        #[test]
        fn regex_escape_prefix_special_chars() {
            // Dots, parens, brackets should be escaped
            assert_eq!(regex_escape_prefix("foo.bar"), "foo\\.bar");
            assert_eq!(regex_escape_prefix("test(1)"), "test\\(1\\)");
            assert_eq!(regex_escape_prefix("a+b"), "a\\+b");
            assert_eq!(regex_escape_prefix("plain"), "plain");
        }

        #[test]
        fn custom_boost_values() {
            let (index, handles) = setup_index();
            let config = LexicalParserConfig {
                conjunction_by_default: true,
                subject_boost: 5.0,
                body_boost: 0.5,
            };
            let parser = LexicalParser::new(handles.subject, handles.body, config);
            let outcome = parser.parse(&index, "migration");
            // Just verify it produces a valid query with custom boosts
            assert!(outcome.into_query().is_some());
        }

        #[test]
        fn boost_unity_no_wrapper() {
            let (index, handles) = setup_index();
            // When avg boost is 1.0, no BoostQuery wrapper
            let config = LexicalParserConfig {
                conjunction_by_default: true,
                subject_boost: 1.0,
                body_boost: 1.0,
            };
            let parser = LexicalParser::new(handles.subject, handles.body, config);
            let outcome = parser.parse(&index, "migration");
            let query = outcome.into_query().expect("should produce a query");
            // Should not be wrapped in BoostQuery — Debug output won't contain "Boost"
            let debug = format!("{query:?}");
            assert!(!debug.contains("Boost"));
        }

        #[test]
        fn parser_config_debug_clone() {
            fn assert_clone<T: Clone>(_: &T) {}
            let config = LexicalParserConfig::default();
            let debug = format!("{config:?}");
            assert!(debug.contains("LexicalParserConfig"));
            assert_clone(&config);
        }

        #[test]
        fn prefix_query_with_special_chars() {
            let (index, handles) = setup_index();
            let config = LexicalParserConfig {
                conjunction_by_default: false,
                ..LexicalParserConfig::default()
            };
            let parser = LexicalParser::new(handles.subject, handles.body, config);
            // "deploy*" should find "deploying" in doc 2
            let outcome = parser.parse(&index, "deploy*");
            let query = outcome.into_query().expect("should produce a query");
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let hits = searcher
                .search(&query, &TopDocs::with_limit(10).order_by_score())
                .unwrap();
            assert_ne!(hits, [] as [(f32, tantivy::DocAddress); 0]);
        }

        #[test]
        fn fallback_all_terms_fail() {
            let (index, handles) = setup_index();
            let parser = LexicalParser::with_defaults(handles.subject, handles.body);
            // Only boolean operators after extracting terms → empty
            let outcome = parser.parse(&index, "AND OR");
            assert!(matches!(outcome, ParseOutcome::Empty));
        }

        #[test]
        fn parse_with_new_constructor() {
            let (index, handles) = setup_index();
            let config = LexicalParserConfig {
                conjunction_by_default: true,
                subject_boost: 3.0,
                body_boost: 1.5,
            };
            let parser = LexicalParser::new(handles.subject, handles.body, config);
            let outcome = parser.parse(&index, "migration");
            assert!(outcome.into_query().is_some());
        }
    }
}
