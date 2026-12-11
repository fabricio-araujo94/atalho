//! Fuzzy search matching and ranking algorithms for Atalho.
//!
//! Provides a high-performance, fzf-inspired fuzzy matching engine that evaluates
//! queries against [`atalho_core::AppEntry`] candidates and produces ranked [`atalho_core::ScoredMatch`] results.

use atalho_core::{AppEntry, Matcher, ScoredMatch};
use rayon::prelude::*;
use std::cell::RefCell;
use std::sync::OnceLock;
use tokio_util::sync::CancellationToken;

// ============================================================================
// Scoring Constants
// ============================================================================

/// Bonus awarded when a matched character directly follows the previously matched character.
/// Rewards tight, contiguous clusters (e.g. "chr" in "Chrome").
pub const BONUS_CONSECUTIVE: i64 = 16;

/// Bonus awarded when a matched character occurs at a word boundary
/// (immediately after '/', '_', '-', '.', whitespace, or a camelCase transition).
pub const BONUS_WORD_BOUNDARY: i64 = 8;

/// Bonus awarded when a match occurs at the first character of the candidate name.
pub const BONUS_START_OF_STRING: i64 = 4;

/// Bonus awarded when the case in candidate matches the query character exactly.
pub const BONUS_CASE_EXACT: i64 = 2;

/// Penalty subtracted for each unmatched character gap between matched query characters.
pub const PENALTY_UNMATCHED_GAP: i64 = 1;

/// Penalty subtracted for each query character not matched (when matching partial patterns).
pub const PENALTY_UNMATCHED_QUERY: i64 = 1;

// ============================================================================
// Thread-Local Scratch Buffers for Zero-Allocation Hot Inner Loop
// ============================================================================

struct MatchScratch {
    char_indices: Vec<usize>,
    normalized_to_original: Vec<usize>,
    chars_target: Vec<char>,
    chars_query_normalized: Vec<char>,
    query_normalized_to_original: Vec<char>,
    chars_orig: Vec<char>,
    match_positions: Vec<usize>,
}

impl MatchScratch {
    const fn new() -> Self {
        Self {
            char_indices: Vec::new(),
            normalized_to_original: Vec::new(),
            chars_target: Vec::new(),
            chars_query_normalized: Vec::new(),
            query_normalized_to_original: Vec::new(),
            chars_orig: Vec::new(),
            match_positions: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.char_indices.clear();
        self.normalized_to_original.clear();
        self.chars_target.clear();
        self.chars_query_normalized.clear();
        self.query_normalized_to_original.clear();
        self.chars_orig.clear();
        self.match_positions.clear();
    }
}

thread_local! {
    static SCRATCH: RefCell<MatchScratch> = const { RefCell::new(MatchScratch::new()) };
}

// ============================================================================
// Fuzzy Matcher Implementation
// ============================================================================

/// High-performance, zero-allocation fuzzy matcher implementing [`atalho_core::Matcher`].
#[derive(Debug, Default, Clone, Copy)]
pub struct FuzzyMatcher;

impl FuzzyMatcher {
    /// Creates a new [`FuzzyMatcher`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Evaluates whether candidate characters match a sequential query and calculates the score.
    ///
    /// Returns `Some((score, match_positions))` if all query characters were sequentially found,
    /// or `None` if the candidate does not contain the query sequence.
    #[allow(clippy::cast_possible_wrap)]
    #[must_use]
    pub fn score_candidate(
        query: &str,
        candidate_name: &str,
        normalized_name: &str,
    ) -> Option<(i64, Vec<usize>)> {
        if query.is_empty() {
            return Some((0, Vec::new()));
        }

        let normalized_query = atalho_core::normalize_name(query);
        Self::score_candidate_with_normalized_query(
            query,
            &normalized_query,
            candidate_name,
            normalized_name,
        )
    }

    #[allow(clippy::cast_possible_wrap)]
    fn score_candidate_with_normalized_query(
        query: &str,
        normalized_query: &str,
        candidate_name: &str,
        normalized_name: &str,
    ) -> Option<(i64, Vec<usize>)> {
        if query.is_empty() {
            return Some((0, Vec::new()));
        }

        if normalized_query.is_empty() {
            return score_literal_query(query, candidate_name);
        }

        SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            scratch.clear();

            for original_char in query.chars() {
                if !original_char.is_ascii_punctuation() {
                    for _ in original_char.to_lowercase() {
                        scratch.query_normalized_to_original.push(original_char);
                    }
                }
            }
            scratch
                .chars_query_normalized
                .extend(normalized_query.chars());
            scratch.chars_target.extend(normalized_name.chars());

            let query_len = scratch.chars_query_normalized.len();
            let target_len = scratch.chars_target.len();

            if query_len > target_len || query_len != scratch.query_normalized_to_original.len() {
                return None;
            }

            // O(n * m) sequential scan finding earliest matching positions
            let mut target_idx = 0;
            for q_idx in 0..query_len {
                let q_char = scratch.chars_query_normalized[q_idx];
                let mut found = false;
                while target_idx < target_len {
                    let t_char = scratch.chars_target[target_idx];
                    if t_char == q_char {
                        scratch.char_indices.push(target_idx);
                        target_idx += 1;
                        found = true;
                        break;
                    }
                    target_idx += 1;
                }
                if !found {
                    return None;
                }
            }

            scratch.chars_orig.extend(candidate_name.chars());
            let MatchScratch {
                chars_orig,
                normalized_to_original,
                ..
            } = &mut *scratch;
            for (original_idx, original_char) in chars_orig.iter().copied().enumerate() {
                if !original_char.is_ascii_punctuation() {
                    normalized_to_original
                        .extend(original_char.to_lowercase().map(|_| original_idx));
                }
            }
            if scratch.normalized_to_original.len() != target_len {
                return None;
            }

            let orig_len = scratch.chars_orig.len();
            let mut score: i64 = 0;
            let mut prev_matched_idx: Option<usize> = None;
            let num_matches = scratch.char_indices.len();

            for pos_in_query in 0..num_matches {
                let idx = scratch.char_indices[pos_in_query];
                let original_idx = scratch.normalized_to_original[idx];
                // 1. Consecutive match bonus
                if let Some(prev) = prev_matched_idx {
                    if idx == prev + 1 {
                        score += BONUS_CONSECUTIVE;
                    } else {
                        // Gap penalty for unmatched characters in candidate between matches
                        let gap = (idx - prev - 1) as i64;
                        score -= gap * PENALTY_UNMATCHED_GAP;
                    }
                } else {
                    // Leading gap penalty before first match
                    let leading_gap = idx as i64;
                    score -= leading_gap * PENALTY_UNMATCHED_GAP;
                }

                // 2. Start of string bonus
                if idx == 0 {
                    score += BONUS_START_OF_STRING;
                }

                // 3. Word boundary bonus
                if original_idx > 0 && is_word_boundary(&scratch.chars_orig, original_idx) {
                    score += BONUS_WORD_BOUNDARY;
                }

                // 4. Exact case match bonus
                if original_idx < orig_len && pos_in_query < query_len {
                    let orig_char = scratch.chars_orig[original_idx];
                    let q_raw_char = scratch.query_normalized_to_original[pos_in_query];
                    if orig_char == q_raw_char {
                        score += BONUS_CASE_EXACT;
                    }
                }

                prev_matched_idx = Some(idx);
                scratch.match_positions.push(original_idx);
            }

            // Penalty for trailing unmatched characters in candidate
            if let Some(last_idx) = prev_matched_idx {
                let trailing_gap = (target_len - last_idx - 1) as i64;
                score -= trailing_gap * PENALTY_UNMATCHED_GAP;
            }

            let positions = scratch.match_positions.clone();
            Some((score, positions))
        })
    }
}

#[allow(clippy::cast_possible_wrap)]
fn score_literal_query(query: &str, candidate_name: &str) -> Option<(i64, Vec<usize>)> {
    let query_chars: Vec<_> = query.chars().collect();
    let candidate_chars: Vec<_> = candidate_name.chars().collect();
    let match_start = candidate_chars
        .windows(query_chars.len())
        .position(|window| window == query_chars)?;
    let match_end = match_start + query_chars.len() - 1;
    let mut score = (query_chars.len() as i64 - 1) * BONUS_CONSECUTIVE;
    score -= (match_start as i64) * PENALTY_UNMATCHED_GAP;
    score -= ((candidate_chars.len() - match_end - 1) as i64) * PENALTY_UNMATCHED_GAP;
    if match_start == 0 {
        score += BONUS_START_OF_STRING;
    } else if is_word_boundary(&candidate_chars, match_start) {
        score += BONUS_WORD_BOUNDARY;
    }
    score += query_chars.len() as i64 * BONUS_CASE_EXACT;

    Some((score, (match_start..=match_end).collect()))
}

/// Checks if character at `idx` in `chars` is located on a word boundary.
///
/// Boundaries occur after: `/`, `_`, `-`, `.`, whitespace, or during a `camelCase` transition.
#[must_use]
pub const fn is_word_boundary(chars: &[char], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }

    let prev = chars[idx - 1];
    let curr = chars[idx];

    // Delimiter boundary
    if prev == '/'
        || prev == '\\'
        || prev == '_'
        || prev == '-'
        || prev == '.'
        || prev.is_whitespace()
    {
        return true;
    }

    // camelCase transition: lower followed by upper
    if prev.is_lowercase() && curr.is_uppercase() {
        return true;
    }

    false
}

impl Matcher for FuzzyMatcher {
    fn search(&self, query: &str, entries: &[AppEntry]) -> Vec<ScoredMatch> {
        self.search_with_cancellation(query, entries, &CancellationToken::new())
            .unwrap_or_default()
    }

    fn search_with_cancellation(
        &self,
        query: &str,
        entries: &[AppEntry],
        token: &CancellationToken,
    ) -> Option<Vec<ScoredMatch>> {
        let trimmed_query = query.trim();

        // Architectural Directive 3: Empty query -> return all entries with score 0 (preserving original order)
        if trimmed_query.is_empty() {
            let mut matches = Vec::with_capacity(entries.len());
            for entry in entries {
                if token.is_cancelled() {
                    return None;
                }
                matches.push(ScoredMatch::new(entry.clone(), 0, Vec::new()));
            }
            return Some(matches);
        }

        if token.is_cancelled() {
            return None;
        }
        let normalized_query = atalho_core::normalize_name(trimmed_query);
        let mut matches = Vec::new();
        for entry in entries {
            if token.is_cancelled() {
                return None;
            }
            if let Some((score, match_positions)) = Self::score_candidate_with_normalized_query(
                trimmed_query,
                &normalized_query,
                &entry.name,
                &entry.normalized_name,
            ) {
                matches.push(ScoredMatch::new(entry.clone(), score, match_positions));
            }
        }

        // Sort descending by score; preserve relative stability on tie
        matches.sort_by_key(|a| std::cmp::Reverse(a.score));
        (!token.is_cancelled()).then_some(matches)
    }
}

// ============================================================================
// Parallel Search Implementation (Rayon)
// ============================================================================

static MATCHER_POOL: OnceLock<Result<rayon::ThreadPool, rayon::ThreadPoolBuildError>> =
    OnceLock::new();

/// Executes fuzzy search in parallel across thread pool partitioning entries with Rayon.
///
/// # Arguments
/// * `entries` - Slice of application entries to search.
/// * `query` - Search query string.
/// * `num_threads` - Retained for API compatibility; the shared pool uses Rayon's default.
#[must_use]
pub fn parallel_search(entries: &[AppEntry], query: &str, _num_threads: usize) -> Vec<ScoredMatch> {
    let trimmed_query = query.trim();
    if trimmed_query.is_empty() {
        return entries
            .iter()
            .map(|e| ScoredMatch::new(e.clone(), 0, Vec::new()))
            .collect();
    }

    let normalized_query = atalho_core::normalize_name(trimmed_query);

    let search_fn = || {
        let mut results: Vec<ScoredMatch> = entries
            .par_iter()
            .filter_map(|entry| {
                FuzzyMatcher::score_candidate_with_normalized_query(
                    trimmed_query,
                    &normalized_query,
                    &entry.name,
                    &entry.normalized_name,
                )
                .map(|(score, positions)| ScoredMatch::new(entry.clone(), score, positions))
            })
            .collect();

        results.par_sort_by(|a, b| b.score.cmp(&a.score));
        results
    };

    let pool = MATCHER_POOL.get_or_init(|| rayon::ThreadPoolBuilder::new().build());
    pool.as_ref()
        .map_or_else(|_| search_fn(), |pool| pool.install(search_fn))
}

#[cfg(test)]
mod tests {
    use super::*;
    use atalho_core::AppSource;

    fn make_app(name: &str) -> AppEntry {
        AppEntry::new(name, format!("C:\\bin\\{name}.exe"), AppSource::StartMenu)
    }

    #[test]
    fn test_empty_query_returns_all_entries_in_order_with_zero_score() {
        let entries = vec![make_app("Alpha"), make_app("Beta"), make_app("Gamma")];
        let matcher = FuzzyMatcher::new();
        let results = matcher.search("", &entries);

        assert_eq!(results.len(), 3);
        assert_eq!(results[0].entry.name, "Alpha");
        assert_eq!(results[0].score, 0);
        assert_eq!(results[0].match_positions, [] as [usize; 0]);
        assert_eq!(results[1].entry.name, "Beta");
        assert_eq!(results[2].entry.name, "Gamma");
    }

    #[test]
    fn test_exact_match_scores_higher_than_prefix_or_subsequence() {
        let entries = vec![
            make_app("Google Chrome Canary"),
            make_app("Google Chrome"),
            make_app("Chrome"),
        ];
        let matcher = FuzzyMatcher::new();
        let results = matcher.search("Chrome", &entries);

        assert_ne!(results.len(), 0);
        assert_eq!(results[0].entry.name, "Chrome");
    }

    #[test]
    fn test_camel_case_word_boundary_bonus() {
        let chars_pascal: Vec<char> = "VisualStudioCode".chars().collect();
        assert!(is_word_boundary(&chars_pascal, 0)); // 'V'
        assert!(is_word_boundary(&chars_pascal, 6)); // 'S'
        assert!(is_word_boundary(&chars_pascal, 12)); // 'C'
        assert!(!is_word_boundary(&chars_pascal, 1)); // 'i'
    }

    #[test]
    fn test_delimiter_word_boundary_bonus() {
        let chars_delim: Vec<char> = "vlc-media_player.app/bin".chars().collect();
        assert!(is_word_boundary(&chars_delim, 4)); // 'm' after '-'
        assert!(is_word_boundary(&chars_delim, 10)); // 'p' after '_'
        assert!(is_word_boundary(&chars_delim, 17)); // 'a' after '.'
        assert!(is_word_boundary(&chars_delim, 21)); // 'b' after '/'

        let chars_extra: Vec<char> = "C:\\Program Files\\app".chars().collect();
        assert!(is_word_boundary(&chars_extra, 3)); // 'P' after '\\'
        assert!(is_word_boundary(&chars_extra, 11)); // 'F' after whitespace
        assert!(is_word_boundary(&chars_extra, 17)); // 'a' after '\\'
    }

    #[test]
    fn test_punctuation_maps_match_positions_to_original_name() {
        let result = FuzzyMatcher::score_candidate("j", "Node.js", "nodejs");

        assert_eq!(result, Some((5, vec![5])));
    }

    #[test]
    fn punctuation_only_queries_match_literal_substrings_only() {
        let entries = vec![
            make_app("Node.js"),
            make_app("File.txt"),
            make_app("No punctuation"),
            make_app("A---B"),
        ];
        let matcher = FuzzyMatcher::new();

        let dot_results = matcher.search(".", &entries);
        assert_eq!(
            dot_results
                .iter()
                .map(|result| result.entry.name.as_str())
                .collect::<Vec<_>>(),
            ["Node.js", "File.txt"]
        );
        assert_eq!(
            FuzzyMatcher::score_candidate("---", "A---B", "ab"),
            Some((36, vec![1, 2, 3]))
        );
        assert_eq!(FuzzyMatcher::score_candidate("---", "A--B", "ab"), None);
    }

    #[test]
    fn mixed_punctuation_query_keeps_case_bonus_aligned() {
        let uppercase_match = FuzzyMatcher::score_candidate("C-H", "CHrome", "chrome")
            .expect("uppercase letters should match");
        let lowercase_match = FuzzyMatcher::score_candidate("C-H", "Chrome", "chrome")
            .expect("lowercase letters should match");

        assert_eq!(uppercase_match.1, [0, 1]);
        assert_eq!(lowercase_match.1, [0, 1]);
        assert!(uppercase_match.0 > lowercase_match.0);
    }

    #[test]
    fn punctuation_only_parallel_search_matches_sequential_search() {
        let entries = vec![
            make_app("Node.js"),
            make_app("File.txt"),
            make_app("No punctuation"),
            make_app("A---B"),
        ];
        let matcher = FuzzyMatcher::new();
        let sequential = matcher.search("---", &entries);
        let parallel = parallel_search(&entries, "---", 2);

        assert_eq!(sequential.len(), 1);
        assert_eq!(sequential[0].entry.name, "A---B");
        assert_eq!(sequential[0].entry.name, parallel[0].entry.name);
        assert_eq!(sequential[0].score, parallel[0].score);
        assert_eq!(sequential[0].match_positions, parallel[0].match_positions);
    }

    #[test]
    fn test_pre_normalized_query_scoring_matches_public_api() {
        let query = "Calc";
        let normalized_query = atalho_core::normalize_name(query);
        let expected = FuzzyMatcher::score_candidate(query, "Calculator", "calculator");
        let actual = FuzzyMatcher::score_candidate_with_normalized_query(
            query,
            &normalized_query,
            "Calculator",
            "calculator",
        );

        assert_eq!(actual, expected);
    }

    #[test]
    fn test_no_match_returns_empty() {
        let entries = vec![make_app("Calculator"), make_app("Notepad")];
        let matcher = FuzzyMatcher::new();
        let results = matcher.search("xyz", &entries);
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn test_search_with_cancelled_token_returns_none() {
        let entries = vec![make_app("Calculator"), make_app("Notepad")];
        let matcher = FuzzyMatcher::new();
        let token = CancellationToken::new();
        token.cancel();

        assert!(
            matcher
                .search_with_cancellation("calc", &entries, &token)
                .is_none()
        );
    }

    #[test]
    fn test_unicode_handling() {
        let entries = vec![make_app("Configurações"), make_app("Área de Trabalho")];
        let matcher = FuzzyMatcher::new();
        let results = matcher.search("config", &entries);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].entry.name, "Configurações");
    }

    #[test]
    fn test_exact_case_bonus_uses_original_query() {
        let upper_query = FuzzyMatcher::score_candidate("Calc", "Calculator", "calculator");
        let lower_query = FuzzyMatcher::score_candidate("calc", "Calculator", "calculator");

        let Some((upper_score, _)) = upper_query else {
            panic!("uppercase query should match");
        };
        let Some((lower_score, _)) = lower_query else {
            panic!("lowercase query should match");
        };
        assert!(upper_score > lower_score);
    }

    #[test]
    fn test_parallel_search_matches_sequential_output() {
        let entries: Vec<_> = (0..128)
            .map(|index| {
                let name = if index % 2 == 0 {
                    format!("Candidate {index} Chrome")
                } else {
                    format!("Candidate {index} Notepad")
                };
                make_app(&name)
            })
            .collect();
        let matcher = FuzzyMatcher::new();
        let seq_results = matcher.search("chr", &entries);
        let par_results = parallel_search(&entries, "chr", 2);
        let repeated_results = parallel_search(&entries, "chr", 4);

        assert_eq!(seq_results.len(), par_results.len());
        assert_eq!(seq_results.len(), repeated_results.len());
        for (s, p) in seq_results.iter().zip(par_results.iter()) {
            assert_eq!(s.entry.name, p.entry.name);
            assert_eq!(s.score, p.score);
            assert_eq!(s.match_positions, p.match_positions);
        }
        for (s, p) in seq_results.iter().zip(repeated_results.iter()) {
            assert_eq!(s.entry.name, p.entry.name);
            assert_eq!(s.score, p.score);
            assert_eq!(s.match_positions, p.match_positions);
        }
    }
}
