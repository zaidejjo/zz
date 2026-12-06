//! Optimized Levenshtein distance with candidate matching.
//!
//! Used for typo suggestions in diagnostics (e.g. "undefined variable" →
//! "did you mean `println`?"). The distance is capped at a small threshold
//! (2–3 depending on name length) for O(n·m) performance on short strings.

/// Maximum edit distance allowed for a suggestion. Scales with name length
/// to avoid noise on very short identifiers.
pub fn max_distance(name: &str) -> u32 {
    max_distance_by_len(name.len())
}

/// Maximum distance based on a numeric length (avoids borrowing the string).
fn max_distance_by_len(len: usize) -> u32 {
    match len {
        0..=3 => 1,
        4..=7 => 2,
        _ => 3,
    }
}

/// Compute the Levenshtein edit distance between two strings.
///
/// Uses a single-row DP approach (O(min(a,b)) space).
pub fn levenshtein(a: &str, b: &str) -> u32 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let alen = a.len();
    let blen = b.len();

    if alen == 0 {
        return blen as u32;
    }
    if blen == 0 {
        return alen as u32;
    }

    // Early exit if length difference already exceeds threshold.
    let len_diff = (alen as i32 - blen as i32).unsigned_abs();
    let shorter_len = alen.min(blen);
    let threshold = max_distance_by_len(shorter_len);
    if len_diff > threshold {
        return len_diff;
    }

    // Single-row DP.
    let mut prev: Vec<u32> = (0..=blen as u32).collect();
    let mut curr: Vec<u32> = vec![0; blen + 1];

    for i in 1..=alen {
        curr[0] = i as u32;
        for j in 1..=blen {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            curr[j] = (prev[j - 1] + cost).min(prev[j] + 1).min(curr[j - 1] + 1);
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    prev[blen]
}

/// Find the best suggestion from a list of candidates.
///
/// Returns `(candidate, distance)` for the closest match within the allowed
/// threshold, or `None` if nothing is close enough.
///
/// Ranking heuristics (applied after raw distance):
/// 1. **Prefix bonus**: candidates sharing a common prefix with `name` get a
///    half-distance bonus (rounded down). This ensures "printn" → "println"
///    (prefix "print") beats "print" (also distance 1 but shorter).
/// 2. **Longer-is-better**: among candidates with equal effective distance,
///    prefer the longer name (more specific match).
pub fn suggest<'a>(name: &str, candidates: &[&'a str]) -> Option<(&'a str, u32)> {
    let threshold = max_distance(name);
    let mut best: Option<(&str, u32, u32)> = None; // (name, raw_dist, effective_dist)

    for &cand in candidates {
        if cand == name {
            return None; // Exact match — no suggestion needed.
        }
        let dist = levenshtein(name, cand);
        if dist > threshold {
            continue;
        }

        // Compute a shared-prefix length for ranking.
        let prefix_len = name
            .chars()
            .zip(cand.chars())
            .take_while(|(a, b)| a == b)
            .count() as u32;

        // Effective distance: subtract floor(prefix_len / 2) as a bonus.
        // This means a candidate sharing 2+ prefix chars beats one sharing 0.
        let prefix_bonus = prefix_len / 2;
        let effective = dist.saturating_sub(prefix_bonus);

        match &best {
            None => best = Some((cand, dist, effective)),
            Some((_, _, best_eff)) if effective < *best_eff => best = Some((cand, dist, effective)),
            Some((_, _, best_eff)) if effective == *best_eff => {
                let (_, _, _) = best.unwrap();
                // On effective-distance tie, prefer longer candidate (more specific).
                if cand.len() > best.unwrap().0.len() {
                    best = Some((cand, dist, effective));
                }
            }
            _ => {}
        }
    }

    best.map(|(name, dist, _)| (name, dist))
}

/// Find all candidates within the Levenshtein threshold, sorted by effective
/// distance then length. Used for ambiguous-fix detection.
///
/// Returns `Vec<(candidate, distance)>` — empty if nothing is close enough.
pub fn suggest_all<'a>(name: &str, candidates: &[&'a str]) -> Vec<(&'a str, u32)> {
    let threshold = max_distance(name);
    let mut results: Vec<(&str, u32, u32)> = Vec::new();

    for &cand in candidates {
        if cand == name {
            continue;
        }
        let dist = levenshtein(name, cand);
        if dist > threshold {
            continue;
        }
        let prefix_len = common_prefix_len(name, cand);
        let prefix_bonus = (prefix_len / 2) as u32;
        let effective = dist.saturating_sub(prefix_bonus);
        results.push((cand, dist, effective));
    }

    // Sort by effective distance, then by shared prefix length (longer first
    // so `pritn` → `print` beats `pritn` → `pid` or `pritn` → `println`),
    // then shorter, then alphabetical for determinism.
    results.sort_by(|a, b| {
        a.2.cmp(&b.2)
            .then_with(|| {
                let pa = common_prefix_len(name, a.0);
                let pb = common_prefix_len(name, b.0);
                pb.cmp(&pa)
            })
            .then_with(|| a.0.len().cmp(&b.0.len()))
            .then_with(|| a.0.cmp(b.0))
    });
    results
        .into_iter()
        .map(|(cand, dist, _)| (cand, dist))
        .collect()
}

/// Length of the shared leading-character prefix of two strings.
pub fn common_prefix_len(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count()
}

/// Length of the shared leading-character prefix of two strings, ignoring
/// ASCII case. Used by [`suggest_top3`] so `Line` matches `line` — a
/// callee whose named type differs only in case from a known function
/// should still get a "did you mean to call ..." note.
pub fn common_prefix_len_ci(a: &str, b: &str) -> usize {
    a.chars()
        .zip(b.chars())
        .take_while(|(x, y)| x.eq_ignore_ascii_case(y))
        .count()
}

/// A suggestion only when it is a clear, high-confidence correction: a
/// single-edit typo that shares a leading character with the intended name,
/// with no equally close alternative. Returns `None` (no hint) rather than
/// risking a wrong hint — a missing hint is better than a misleading one.
pub fn suggest_confident<'a>(name: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let all = suggest_all(name, candidates);
    // Only single-edit typos are reliable enough for a lone hint; filter out
    // anything farther so a farther-but-longer candidate cannot shadow a
    // closer one.
    let close: Vec<(&str, u32)> = all.iter().filter(|(_, d)| *d <= 1).copied().collect();
    let (best, dist) = close.first()?;
    // Must share at least one leading character; a distance-1 edit with no
    // shared prefix (e.g. "abc" -> "xbc") is too likely to be wrong.
    if common_prefix_len(name, best) == 0 {
        return None;
    }
    // If a runner-up is equally close, do not pick a single winner: that
    // would be a guess, not a confident correction.
    if close.len() > 1 && close[1].1 == *dist {
        return None;
    }
    Some(best)
}

/// Up to three confident suggestions for ambiguous "did you mean" display.
/// Each shares a leading character and is within the max edit distance for
/// the name length (transpositions like `pritn` → `print` are distance 2).
pub fn suggest_top3<'a>(name: &str, candidates: &[&'a str]) -> Vec<&'a str> {
    let threshold = max_distance(name);
    suggest_all(name, candidates)
        .into_iter()
        .filter(|(_, dist)| *dist <= threshold)
        .filter(|(cand, _)| common_prefix_len_ci(name, cand) >= 1)
        .take(3)
        .map(|(cand, _)| cand)
        .collect()
}

/// Optional ranking signals the caller can supply to break spelling ties.
///
/// All fields are optional; passing `None` for a field means "no signal".
#[derive(Debug, Clone, Default)]
pub struct RankSignals<'a> {
    /// Per-candidate signature-fit score (0 = the call-site args match the
    /// candidate's params well; higher = worse fit). Must parallel
    /// `candidates` in length if provided.
    pub signature_fit: Option<&'a [u32]>,
    /// Module heads already imported by the caller. Candidates whose module
    /// head is in this list get a module-match bonus.
    pub imported_modules: &'a [&'a str],
}

/// A scored suggestion: lower `effective` ranks higher.
#[derive(Debug, Clone)]
pub struct Scored<'a> {
    /// The candidate name.
    pub candidate: &'a str,
    /// Raw Levenshtein distance.
    pub edit_dist: u32,
    /// Effective distance after the prefix bonus.
    pub edit_effective: u32,
    /// Signature-fit score supplied by the caller (0 if none).
    pub signature_fit: u32,
    /// Module-match bonus (0 if the candidate's module is imported, else 1).
    pub module_match: u32,
    /// Blended score: lower is a better suggestion.
    pub effective: u32,
}

/// The module head of a qualified candidate name (`fs` in `fs.delete`),
/// or `None` for bare builtins (`println`).
fn candidate_module(cand: &str) -> Option<&str> {
    cand.split('.').next()
}

/// Compute a signature-fit score (lower is a better fit).
///
/// - `n_params` — number of parameters the candidate function expects
/// - `n_args` — number of arguments at the call site
/// - `type_matches` — for each position up to `min(n_params, n_args)`,
///   whether the argument's type matches the parameter's type
/// - `ret_matches` — whether the return type fits the expected context
///
/// A perfect match (same arity, all types match, return fits) returns `0`.
/// Each arity difference costs 3 points; each type mismatch costs 1 point;
/// a return-type mismatch costs 2 points.
pub fn signature_fit_for(
    n_params: usize,
    n_args: usize,
    type_matches: &[bool],
    ret_matches: bool,
) -> u32 {
    let mut score: u32 = 0;
    // Arity mismatch is the strongest signal.
    score += n_params.abs_diff(n_args) as u32 * 3;
    // Type mismatches at shared positions.
    let limit = n_params.min(n_args);
    for &m in type_matches.iter().take(limit) {
        if !m {
            score += 1;
        }
    }
    // Return-type mismatch.
    if !ret_matches {
        score += 2;
    }
    score
}

/// Ranked suggestions blending spelling distance with caller signals.
///
/// Lower `effective` is a better suggestion. The blend is:
///
/// ```text
/// effective = edit_effective + signature_fit + module_match
/// ```
///
/// where `edit_effective` is the Levenshtein distance minus the prefix
/// bonus (as in [`suggest_all`]), `signature_fit` is caller-supplied (0 if
/// absent), and `module_match` is 0 when the candidate's module is already
/// imported and 1 otherwise.
pub fn suggest_ranked<'a>(
    name: &str,
    candidates: &[&'a str],
    signals: Option<&RankSignals<'a>>,
) -> Vec<Scored<'a>> {
    let default_signals = RankSignals::default();
    let signals = signals.unwrap_or(&default_signals);
    let threshold = max_distance(name);
    let mut results: Vec<Scored<'a>> = Vec::new();

    for (i, &cand) in candidates.iter().enumerate() {
        if cand == name {
            continue;
        }
        let dist = levenshtein(name, cand);
        if dist > threshold {
            continue;
        }
        let prefix_len = common_prefix_len(name, cand);
        let prefix_bonus = (prefix_len / 2) as u32;
        let edit_effective = dist.saturating_sub(prefix_bonus);

        // Signature fit: 0 if no signal, else the caller's score.
        let signature_fit = signals
            .signature_fit
            .and_then(|fit| fit.get(i).copied())
            .unwrap_or(0);

        // Module match: 0 if the candidate's module is imported, else 1.
        let module_match = candidate_module(cand)
            .map(|mod_| {
                if signals.imported_modules.contains(&mod_) {
                    0
                } else {
                    1
                }
            })
            .unwrap_or(0);

        let effective = edit_effective
            .saturating_add(signature_fit)
            .saturating_add(module_match);

        results.push(Scored {
            candidate: cand,
            edit_dist: dist,
            edit_effective,
            signature_fit,
            module_match,
            effective,
        });
    }

    results.sort_by(|a, b| {
        a.effective
            .cmp(&b.effective)
            .then_with(|| a.edit_dist.cmp(&b.edit_dist))
            .then_with(|| {
                let pa = common_prefix_len(name, a.candidate);
                let pb = common_prefix_len(name, b.candidate);
                pb.cmp(&pa)
            })
            .then_with(|| a.candidate.len().cmp(&b.candidate.len()))
            .then_with(|| a.candidate.cmp(b.candidate))
    });

    results
}

/// Top ranked suggestions, filtered to confident matches (shared leading
/// character, within the max edit distance). Returns up to 3.
pub fn suggest_ranked_top3<'a>(
    name: &str,
    candidates: &[&'a str],
    signals: Option<&RankSignals<'a>>,
) -> Vec<&'a str> {
    suggest_ranked(name, candidates, signals)
        .into_iter()
        .filter(|s| common_prefix_len_ci(name, s.candidate) >= 1)
        .take(3)
        .map(|s| s.candidate)
        .collect()
}

/// Suggest a correction for a dotted path (`env.tmp_dir` → `env.temp_dir`).
///
/// Plain Levenshtein over the whole string misses these: the shared
/// `env.` prefix plus a 1-char tail typo already exceeds the threshold.
/// Instead, match segment-wise — a candidate qualifies when its head
/// segments equal the name's (or are themselves within threshold) and its
/// final segment is within threshold of the name's final segment.
/// Returns the full corrected path.
pub fn suggest_dotted<'a>(name: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let mut name_segs: Vec<&str> = name.split('.').collect();
    if name_segs.len() < 2 {
        return None;
    }
    let name_tail = name_segs.pop().unwrap();
    let mut best: Option<(&'a str, u32)> = None;
    for &cand in candidates {
        if cand == name {
            continue;
        }
        let mut cand_segs: Vec<&str> = cand.split('.').collect();
        if cand_segs.len() != name_segs.len() + 1 {
            continue;
        }
        let cand_tail = cand_segs.pop().unwrap();
        // Heads must match closely (exact, or a small typo like `evn`).
        let mut head_dist = 0u32;
        let mut heads_ok = true;
        for (a, b) in name_segs.iter().zip(cand_segs.iter()) {
            if a != b {
                let d = levenshtein(a, b);
                if d > max_distance(a) {
                    heads_ok = false;
                    break;
                }
                head_dist += d;
            }
        }
        if !heads_ok {
            continue;
        }
        let tail_dist = levenshtein(name_tail, cand_tail);
        if tail_dist > max_distance(name_tail) || (head_dist == 0 && tail_dist == 0) {
            continue;
        }
        let total = head_dist + tail_dist;
        // Strictly better wins; ties break by name so the result does
        // not depend on candidate (HashMap iteration) order.
        let better = match best {
            None => true,
            Some((bcand, d)) => total < d || (total == d && cand < bcand),
        };
        if better {
            best = Some((cand, total));
        }
    }
    best.map(|(cand, _)| cand)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotted_tail_typo() {
        let cands = vec![
            "std.env.temp_dir",
            "env.temp_dir",
            "std.env.cwd",
            "temp_dir",
        ];
        assert_eq!(suggest_dotted("env.tmp_dir", &cands), Some("env.temp_dir"));
        assert_eq!(
            suggest_dotted("std.env.tmp_dir", &cands),
            Some("std.env.temp_dir")
        );
    }

    #[test]
    fn dotted_rejects_wrong_head_and_far_tails() {
        let cands = vec!["std.env.temp_dir", "env.temp_dir"];
        assert_eq!(suggest_dotted("fs.tmp_dir", &cands), None);
        assert_eq!(suggest_dotted("env.zzzzzz", &cands), None);
        assert_eq!(suggest_dotted("tmp_dir", &cands), None);
        assert_eq!(suggest_dotted("env.temp_dir", &cands), None);
    }

    #[test]
    fn identical_strings_zero() {
        assert_eq!(levenshtein("hello", "hello"), 0);
    }

    #[test]
    fn single_insertion() {
        assert_eq!(levenshtein("hell", "hello"), 1);
    }

    #[test]
    fn single_deletion() {
        assert_eq!(levenshtein("hello", "hell"), 1);
    }

    #[test]
    fn single_substitution() {
        assert_eq!(levenshtein("hello", "hallo"), 1);
    }

    #[test]
    fn two_edits() {
        assert_eq!(levenshtein("hello", "halo"), 2);
    }

    #[test]
    fn empty_string() {
        assert_eq!(levenshtein("", "abc"), 3);
    }

    #[test]
    fn both_empty() {
        assert_eq!(levenshtein("", ""), 0);
    }

    #[test]
    fn suggest_finds_close_match() {
        let candidates = vec!["println", "print", "format", "panic"];
        let (suggestion, dist) = suggest("prntln", &candidates).unwrap();
        assert_eq!(suggestion, "println");
        assert!(dist <= 2, "distance {dist} should be <= 2");
    }

    #[test]
    fn suggest_no_match_too_far() {
        let candidates = vec!["alpha", "bravo"];
        assert!(suggest("zzz", &candidates).is_none());
    }

    #[test]
    fn suggest_exact_match_returns_none() {
        let candidates = vec!["hello"];
        assert!(suggest("hello", &candidates).is_none());
    }

    #[test]
    fn suggest_prefers_shorter_on_tie() {
        let candidates = vec!["abcd", "abcde"];
        let (suggestion, _) = suggest("abcdf", &candidates).unwrap();
        assert_eq!(suggestion, "abcde");
    }

    #[test]
    fn suggest_prefix_beats_shorter() {
        // "printn" → "println" (prefix "print", dist 1) should beat
        // "print" (dist 1, no prefix bonus beyond what "println" gets).
        let candidates = vec!["print", "println", "format", "panic"];
        let (suggestion, _) = suggest("printn", &candidates).unwrap();
        assert_eq!(suggestion, "println");
    }

    #[test]
    fn suggest_prefix_beats_nonprefix() {
        // "prntln" should suggest "println" (shares prefix "prn"), not "print".
        let candidates = vec!["print", "println", "format", "panic"];
        let (suggestion, _) = suggest("prntln", &candidates).unwrap();
        assert_eq!(suggestion, "println");
    }

    #[test]
    fn suggest_all_returns_multiple_candidates() {
        // "heigth" → both "heighth" (dist=1) and "height" (dist=2) qualify.
        let candidates = vec!["height", "heighth", "weight", "width"];
        let all = suggest_all("heigth", &candidates);
        assert!(
            all.len() >= 2,
            "expected at least 2 candidates, got {}",
            all.len()
        );
        // Both present.
        let names: Vec<&str> = all.iter().map(|(n, _)| *n).collect();
        assert!(names.contains(&"height"));
        assert!(names.contains(&"heighth"));
    }

    #[test]
    fn suggest_all_empty_when_no_match() {
        let candidates = vec!["foo", "bar"];
        let all = suggest_all("xyz", &candidates);
        assert!(all.is_empty());
    }

    #[test]
    fn suggest_confident_gives_no_wrong_hint() {
        // Clear single-edit typos sharing a prefix are confident.
        assert_eq!(
            suggest_confident("printx", &["println", "print", "format"]),
            Some("print")
        );
        // Distance 1 with no shared prefix: too likely wrong → no hint.
        assert_eq!(suggest_confident("abc", &["xbc", "ayc", "abz"]), None);
        // Distance 2+: no hint even if a candidate exists.
        assert_eq!(suggest_confident("heigth", &["eight"]), None);
        // Single-edit with a shared prefix is confident.
        assert_eq!(
            suggest_confident("heigth", &["height", "heighth"]),
            Some("heighth")
        );
        // Ambiguous single-edit among multiple: no single confident hint.
        assert_eq!(
            suggest_confident("printn", &["println", "print", "format"]),
            None
        );
        // Nothing close enough → no hint.
        assert_eq!(suggest_confident("zzzzz", &["alpha", "bravo"]), None);
    }

    #[test]
    fn suggest_top3_returns_confident_candidates() {
        // "printn" → confident candidates sharing a prefix, dist 1 each.
        // Longer shared prefix ("print" with 5 shared chars) ranks before
        // shorter shared prefix ("println" with 4 shared chars).
        let top = suggest_top3("printn", &["println", "print", "plntln", "format", "panic"]);
        assert_eq!(top, vec!["print", "println"]);
        // Nothing confident when all matches are far / prefix-less.
        let empty = suggest_top3("zzzzz", &["alpha", "bravo"]);
        assert!(empty.is_empty());
        // Capped at three.
        let many = suggest_top3("abc", &["abcd", "abce", "abcf", "abcg", "abch"]);
        assert_eq!(many.len(), 3);
    }

    #[test]
    fn suggest_top3_matches_case_insensitively() {
        // A callee whose named type differs only in case from a known
        // function still gets a "did you mean to call ..." note. `Line`
        // vs `line` is distance 1 but shares no case-sensitive prefix.
        let top = suggest_top3("Line", &["line"]);
        assert_eq!(top, vec!["line"]);
    }

    #[test]
    fn suggest_ranked_orders_by_effective_score() {
        // All distance-1 from "printn", but "println" shares the longest
        // prefix ("print"), so it ranks first.
        let ranked = suggest_ranked("printn", &["println", "print", "format", "panic"], None);
        assert!(!ranked.is_empty());
        let top2: Vec<&str> = ranked.iter().take(2).map(|s| s.candidate).collect();
        assert!(top2.contains(&"print"));
        assert!(top2.contains(&"println"));
        // Effective scores are ascending.
        let scores: Vec<u32> = ranked.iter().map(|s| s.effective).collect();
        let mut sorted = scores.clone();
        sorted.sort();
        assert_eq!(scores, sorted);
    }

    #[test]
    fn suggest_ranked_module_match_bonus() {
        // Both candidates qualify; "fs" is imported so "fs.remove" gets the
        // module-match bonus and ranks first.
        let signals = RankSignals {
            signature_fit: None,
            imported_modules: &["fs"],
        };
        let ranked = suggest_ranked("xs.remove", &["std.remove", "fs.remove"], Some(&signals));
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].candidate, "fs.remove");
        assert_eq!(ranked[0].module_match, 0);
        assert_eq!(ranked[1].candidate, "std.remove");
        assert_eq!(ranked[1].module_match, 1);
    }

    #[test]
    fn suggest_ranked_signature_fit_breaks_tie() {
        // "abc" and "abd" are both distance 1 from "ab" with the same
        // prefix, so they tie on spelling; signature fit breaks the tie.
        let signals = RankSignals {
            signature_fit: Some(&[0, 5]),
            imported_modules: &[],
        };
        let ranked = suggest_ranked("ab", &["abc", "abd"], Some(&signals));
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].candidate, "abc");
        assert_eq!(ranked[0].signature_fit, 0);
        assert_eq!(ranked[1].candidate, "abd");
        assert_eq!(ranked[1].signature_fit, 5);
    }

    #[test]
    fn suggest_ranked_top3_capped() {
        let many = suggest_ranked_top3("abc", &["abcd", "abce", "abcf", "abcg", "abch"], None);
        assert_eq!(many.len(), 3);
    }

    #[test]
    fn signature_fit_for_perfect_match() {
        // Same arity, all types match, return fits → score 0.
        let score = signature_fit_for(2, 2, &[true, true], true);
        assert_eq!(score, 0);
    }

    #[test]
    fn signature_fit_for_arity_mismatch() {
        // Candidate expects 2 params, call site passes 4 → arity diff of 2 costs 6.
        let score = signature_fit_for(2, 4, &[true, true], true);
        assert_eq!(score, 6);
    }

    #[test]
    fn signature_fit_for_type_mismatch() {
        // Same arity, one type mismatch → cost 1.
        let score = signature_fit_for(2, 2, &[true, false], true);
        assert_eq!(score, 1);
    }

    #[test]
    fn signature_fit_for_return_mismatch() {
        // Same arity, all types match, return doesn't fit → cost 2.
        let score = signature_fit_for(1, 1, &[true], false);
        assert_eq!(score, 2);
    }

    #[test]
    fn signature_fit_for_combined() {
        // Arity diff of 1 (cost 3) + one type mismatch (cost 1) + return mismatch (cost 2) = 6.
        let score = signature_fit_for(2, 3, &[true, false], false);
        assert_eq!(score, 6);
    }

    #[test]
    fn signature_fit_for_empty() {
        // Zero-arg function called with zero args → score 0.
        let score = signature_fit_for(0, 0, &[], true);
        assert_eq!(score, 0);
        // Zero-arg function called with 2 args → cost 6.
        let score = signature_fit_for(0, 2, &[], true);
        assert_eq!(score, 6);
    }
}
