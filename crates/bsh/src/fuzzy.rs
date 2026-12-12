//! The composer's fuzzy matcher: skim's own subsequence scoring, one
//! implementation for every card that filters rows.

use std::ops::Range;
use std::sync::OnceLock;

use skim::fuzzy_matcher::FuzzyMatcher;
use skim::fuzzy_matcher::skim::SkimMatcherV2;

/// One candidate that matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hit {
    /// The candidate's index in the caller's own list.
    pub(crate) index: usize,
    /// skim's score; larger is a better match.
    pub(crate) score: i64,
    /// The matched CHARACTER indices in the candidate, in order.
    pub(crate) chars: Vec<usize>,
}

/// The one configured matcher.
fn matcher() -> &'static SkimMatcherV2 {
    static MATCHER: OnceLock<SkimMatcherV2> = OnceLock::new();
    MATCHER.get_or_init(SkimMatcherV2::default)
}

/// Score one candidate, or none when the needle is not a subsequence of it.
pub(crate) fn score(choice: &str, needle: &str) -> Option<i64> {
    matcher().fuzzy_match(choice, needle)
}

/// Score one candidate and return the matched character indices too.
pub(crate) fn hit(choice: &str, needle: &str) -> Option<(i64, Vec<usize>)> {
    matcher().fuzzy_indices(choice, needle)
}

/// Every candidate that matches, best first.
pub(crate) fn rank<'a>(needle: &str, choices: impl IntoIterator<Item = &'a str>) -> Vec<Hit> {
    let mut hits: Vec<Hit> = choices
        .into_iter()
        .enumerate()
        .filter_map(|(index, choice)| {
            let (score, chars) = hit(choice, needle)?;
            Some(Hit {
                index,
                score,
                chars,
            })
        })
        .collect();
    hits.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then(left.index.cmp(&right.index))
    });
    hits
}

/// The byte ranges of the matched characters that fall inside `range`, relative
/// to `range.start`.
pub(crate) fn runs_in(text: &str, chars: &[usize], range: Range<usize>) -> Vec<(usize, usize)> {
    // char index -> byte offset, with one extra entry for the end of the text.
    let offsets: Vec<usize> = text
        .char_indices()
        .map(|(byte, _)| byte)
        .chain(std::iter::once(text.len()))
        .collect();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for &char_index in chars {
        let (Some(&start), Some(&end)) = (offsets.get(char_index), offsets.get(char_index + 1))
        else {
            continue;
        };
        if start < range.start || end > range.end {
            continue;
        }
        let start = start - range.start;
        let end = end - range.start;
        match runs.last_mut() {
            Some(last) if last.1 == start => last.1 = end,
            _ => runs.push((start, end)),
        }
    }
    runs
}

/// The byte range of the first case-insensitive occurrence of `needle` in
/// `text`, for a PROSE field.
pub(crate) fn substring_runs(text: &str, needle: &str) -> Vec<(usize, usize)> {
    let needle = needle.trim();
    if needle.is_empty() {
        return Vec::new();
    }
    if needle.chars().any(char::is_uppercase) {
        return match text.find(needle) {
            Some(start) => vec![(start, start + needle.len())],
            None => Vec::new(),
        };
    }
    let lowered_text = text.to_lowercase();
    let lowered_needle = needle.to_lowercase();
    if lowered_text.len() != text.len() || lowered_needle.len() != needle.len() {
        return Vec::new();
    }
    match lowered_text.find(&lowered_needle) {
        Some(start) => vec![(start, start + needle.len())],
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_needle_matches_across_gaps() {
        // The contract the reader was promised: "ab" matches *a*b*.
        let (_, chars) = hit("a---b", "ab").expect("a...b matches");
        assert_eq!(chars, vec![0, 4]);
        assert!(hit("crates/bsh/src/ui/slash_palette.rs", "supal").is_some());
    }

    #[test]
    fn order_is_respected() {
        assert!(hit("ab", "ba").is_none(), "b must come after a");
        assert!(hit("abc", "ac").is_some());
    }

    #[test]
    fn a_tighter_match_scores_higher() {
        let tight = score("slash_palette.rs", "slash").expect("prefix matches");
        let loose = score("s---l---a---s---h.rs", "slash").expect("scattered matches");
        assert!(tight > loose, "{tight} should beat {loose}");
    }

    #[test]
    fn rank_is_best_first_and_stable() {
        let hits = rank("ab", ["xxab", "ab", "axb"]);
        assert_eq!(hits[0].index, 1, "the exact prefix is first");
        let mut scores: Vec<i64> = hits.iter().map(|hit| hit.score).collect();
        scores.sort_by(|left, right| right.cmp(left));
        assert_eq!(hits.iter().map(|hit| hit.score).collect::<Vec<_>>(), scores);
        // Ties keep the input order: two equal rows keep their indices.
        let tied = rank("x", ["ax", "bx"]);
        assert_eq!(tied.len(), 2);
        assert!(tied[0].index < tied[1].index);
    }

    #[test]
    fn a_blank_needle_ranks_nothing_to_change() {
        let hits = rank("", ["b", "a"]);
        assert_eq!(
            hits.iter().map(|hit| hit.index).collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    #[test]
    fn runs_are_relative_to_the_slice() {
        let text = "src/ui/slash_palette.rs";
        let (_, chars) = hit(text, "slash").expect("matches");
        let label_start = text.find("slash_palette").expect("label present");
        let runs = runs_in(text, &chars, label_start..text.len());
        assert_eq!(runs, vec![(0, 5)], "the label slice starts at the basename");
    }

    #[test]
    fn cjk_indices_are_characters_not_bytes() {
        // Three CJK characters are nine bytes but three character indices.
        let text = "文件夹/slash.rs";
        let (_, chars) = hit(text, "slash").expect("matches after CJK");
        let runs = runs_in(text, &chars, 0..text.len());
        let byte_start = text.find("slash").expect("present");
        assert_eq!(runs, vec![(byte_start, byte_start + 5)]);
    }

    #[test]
    fn consecutive_characters_coalesce() {
        let text = "abcdef";
        assert_eq!(
            runs_in(text, &[1, 2, 3], 0..text.len()),
            vec![(1, 4)],
            "three adjacent characters are one run"
        );
        assert_eq!(
            runs_in(text, &[1, 2, 4], 0..text.len()),
            vec![(1, 3), (4, 5)]
        );
    }

    #[test]
    fn characters_outside_the_slice_are_dropped() {
        let text = "src/ui/file.rs";
        let runs = runs_in(text, &[0, 7], 7..text.len());
        assert_eq!(runs, vec![(0, 1)], "only the character inside the slice");
    }

    #[test]
    fn an_out_of_range_character_is_ignored() {
        let text = "abc";
        assert!(runs_in(text, &[99], 0..text.len()).is_empty());
    }

    #[test]
    fn a_prose_needle_follows_smart_case() {
        // A lowercase needle ignores case, exactly like the fuzzy half.
        assert_eq!(
            substring_runs("Enter or leave PLAN mode", "plan"),
            vec![(15, 19)]
        );
        assert_eq!(
            substring_runs("Enter or leave plan mode", "plan"),
            vec![(15, 19)]
        );
        // An uppercase needle is case-sensitive: it must not reach a
        // mixed-case row through the prose fallback.
        assert!(substring_runs("Enter or leave plan mode", "PLAN").is_empty());
        assert_eq!(
            substring_runs("Enter or leave PLAN mode", "PLAN"),
            vec![(15, 19)]
        );
        assert!(
            substring_runs("Compact older conversation history", "mot").is_empty(),
            "a scattered subsequence is not a prose match"
        );
    }

    #[test]
    fn a_prose_needle_maps_cjk_bytes() {
        let text = "打开 plan 模式";
        let runs = substring_runs(text, "plan");
        let start = text.find("plan").expect("present");
        assert_eq!(runs, vec![(start, start + 4)]);
    }
}
