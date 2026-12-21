use std::collections::HashSet;

use amber_core::proto::SearchResult;

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 200;
const MAX_QUERY_CHARS: usize = 256;
const MAX_PREVIEW_CHARS: usize = 240;

#[derive(Clone, Copy)]
enum StripState {
    Text,
    Escape,
    Csi,
    ControlString { escape: bool },
}

/// Remove terminal control sequences without interpreting cursor movement or
/// constructing a screen. The result is only a searchable text approximation
/// of the retained raw-byte ring, never a second terminal emulator.
pub fn sanitize_scrollback(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len());
    let mut state = StripState::Text;
    let mut i = 0;
    while i < bytes.len() {
        match state {
            StripState::Text => {
                // Copy a whole run of verbatim bytes at once instead of
                // pushing byte by byte. A run ends at ESC, tab, or any
                // other C0/DEL control, handled one byte at a time below.
                let start = i;
                while i < bytes.len() {
                    let byte = bytes[i];
                    if byte == b'\n' || (0x20..=0x7e).contains(&byte) || byte >= 0x80 {
                        i += 1;
                    } else {
                        break;
                    }
                }
                out.extend_from_slice(&bytes[start..i]);
                if i >= bytes.len() {
                    break;
                }
                let byte = bytes[i];
                i += 1;
                match byte {
                    0x1b => state = StripState::Escape,
                    b'\t' => out.push(b' '),
                    _ => {}
                }
            }
            StripState::Escape => {
                let byte = bytes[i];
                i += 1;
                state = match byte {
                    b'[' => StripState::Csi,
                    b']' | b'P' | b'_' | b'^' | b'X' => StripState::ControlString { escape: false },
                    _ => StripState::Text,
                };
            }
            StripState::Csi => {
                while i < bytes.len() {
                    let byte = bytes[i];
                    i += 1;
                    if (0x40..=0x7e).contains(&byte) {
                        state = StripState::Text;
                        break;
                    }
                }
            }
            StripState::ControlString { mut escape } => {
                while i < bytes.len() {
                    let byte = bytes[i];
                    i += 1;
                    if byte == 0x07 || (escape && byte == b'\\') {
                        state = StripState::Text;
                        break;
                    }
                    escape = byte == 0x1b;
                    state = StripState::ControlString { escape };
                }
            }
        }
    }
    // Reuse the buffer when it is already valid UTF-8 (the common case);
    // only invalid rings pay for the lossy conversion.
    match String::from_utf8(out) {
        Ok(text) => text,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    }
}

fn preview(line: &str) -> String {
    // Same output as joining the whitespace-separated words with single
    // spaces and taking the first MAX_PREVIEW_CHARS characters, but without
    // materializing every word of a potentially huge line first.
    let mut out = String::new();
    let mut taken = 0usize;
    for word in line.split_whitespace() {
        if taken > 0 {
            if taken >= MAX_PREVIEW_CHARS {
                break;
            }
            out.push(' ');
            taken += 1;
        }
        for ch in word.chars() {
            if taken >= MAX_PREVIEW_CHARS {
                return out;
            }
            out.push(ch);
            taken += 1;
        }
    }
    out
}

pub fn validate_query(query: &str) -> anyhow::Result<&str> {
    let query = query.trim();
    let query_chars = query.chars().count();
    if query_chars == 0 {
        anyhow::bail!("search query is empty");
    }
    if query_chars > MAX_QUERY_CHARS {
        anyhow::bail!("search query exceeds {MAX_QUERY_CHARS} characters");
    }
    Ok(query)
}

/// A query validated and normalized exactly once per search: the trimmed,
/// Unicode-lowercased needle plus the effective hit limit. Preparing once
/// keeps per-ring scans from re-trimming, re-lowercasing the needle, and
/// re-deriving the limit for every pane.
pub(crate) struct PreparedSearch {
    needle: String,
    needle_ascii: bool,
    limit: usize,
}

impl PreparedSearch {
    pub(crate) fn limit(&self) -> usize {
        self.limit
    }
}

pub(crate) fn prepare_search(query: &str, limit: u16) -> anyhow::Result<PreparedSearch> {
    let query = validate_query(query)?;
    let needle = query.to_lowercase();
    let needle_ascii = needle.is_ascii();
    Ok(PreparedSearch {
        needle,
        needle_ascii,
        limit: if limit == 0 {
            DEFAULT_LIMIT
        } else {
            usize::from(limit).min(MAX_LIMIT)
        },
    })
}

/// Whether `line` contains the prepared needle under the historical
/// Unicode-lowercase rule. An all-ASCII line against an all-ASCII needle
/// takes a reusable-buffer fast path (ASCII lowercasing is its own
/// `to_lowercase`); anything non-ASCII falls back to `to_lowercase` on both
/// sides, preserving expansions (U+0130) and context-sensitive mappings
/// (final sigma) exactly. The ASCII path folds into the caller's scratch
/// `String` and uses `str::contains` rather than comparing every window:
/// a no-hit line that nearly matches at each offset made the window scan
/// quadratic in the needle length.
fn line_matches(line: &str, prepared: &PreparedSearch, scratch: &mut String) -> bool {
    if prepared.needle_ascii && line.is_ascii() {
        if prepared.needle.len() > line.len() {
            return false;
        }
        scratch.clear();
        scratch.push_str(line);
        scratch.make_ascii_lowercase();
        scratch.contains(prepared.needle.as_str())
    } else {
        line.to_lowercase().contains(&prepared.needle)
    }
}

/// Scan one ring's bytes into `results`, stopping at the prepared limit.
/// Returns `true` when cancelled (the caller must discard `results`).
/// Cancellation is checked before every line, so a superseded scan abandons
/// long rings promptly instead of only between panes. The sanitized text
/// and the lowercase scratch buffer live only for this call: callers capture
/// and scan one ring at a time, so memory stays at one ring, never all rings.
pub(crate) fn search_ring_cancellable(
    name: &str,
    bytes: &[u8],
    prepared: &PreparedSearch,
    cancelled: &dyn Fn() -> bool,
    results: &mut Vec<SearchResult>,
) -> bool {
    if results.len() >= prepared.limit {
        return false;
    }
    let text = sanitize_scrollback(bytes);
    let mut scratch = String::new();
    for (index, line) in text.lines().enumerate() {
        if cancelled() {
            return true;
        }
        if line_matches(line, prepared, &mut scratch) {
            results.push(SearchResult {
                name: name.to_string(),
                line: u32::try_from(index + 1).unwrap_or(u32::MAX),
                preview: preview(line),
            });
            if results.len() >= prepared.limit {
                return false;
            }
        }
    }
    false
}

/// Cancellable search over point-in-time ring snapshots. `None` means a newer
/// request on the same connection superseded this work; stale workers then send
/// no reply and release their bounded copies promptly.
pub fn search_snapshots_cancellable(
    query: &str,
    sessions: &[(String, Vec<u8>)],
    names: &[String],
    limit: u16,
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<Option<Vec<SearchResult>>> {
    let prepared = prepare_search(query, limit)?;
    let wanted: HashSet<&str> = names.iter().map(String::as_str).collect();
    let mut ordered: Vec<_> = sessions.iter().collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0));
    let mut results = Vec::new();
    for (name, bytes) in ordered {
        if cancelled() { return Ok(None) }
        if !wanted.is_empty() && !wanted.contains(name.as_str()) {
            continue;
        }
        if search_ring_cancellable(name, bytes, &prepared, cancelled, &mut results) {
            return Ok(None);
        }
        if results.len() >= prepared.limit {
            break;
        }
    }
    Ok(Some(results))
}

/// Non-cancellable wrapper used by pure/unit callers.
pub fn search_snapshots(
    query: &str,
    sessions: &[(String, Vec<u8>)],
    names: &[String],
    limit: u16,
) -> anyhow::Result<Vec<SearchResult>> {
    Ok(search_snapshots_cancellable(query, sessions, names, limit, &|| false)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_terminal_controls_without_emulating_a_screen() {
        let bytes = b"plain \x1b[31mred\x1b[0m\n\x1b]2;secret title\x07next\x1bPignored\x1b\\ end\r\n";
        assert_eq!(sanitize_scrollback(bytes), "plain red\nnext end\n");
    }

    #[test]
    fn strips_c0_backspace_and_survives_invalid_utf8() {
        let bytes = b"a\x08b\x00c\xff\n";
        assert_eq!(sanitize_scrollback(bytes), "abc�\n");
    }

    #[test]
    fn search_is_scoped_ordered_case_insensitive_and_globally_limited() {
        let sessions = vec![
            ("z".to_string(), b"Needle z\n".to_vec()),
            ("a".to_string(), b"one\nNEEDLE a\nneedle b\n".to_vec()),
            ("skip".to_string(), b"needle hidden\n".to_vec()),
        ];
        let results = search_snapshots("needle", &sessions, &["z".into(), "a".into()], 2).unwrap();
        assert_eq!(results, vec![
            SearchResult { name: "a".into(), line: 2, preview: "NEEDLE a".into() },
            SearchResult { name: "a".into(), line: 3, preview: "needle b".into() },
        ]);
    }

    #[test]
    fn empty_scope_means_all_and_preview_is_normalized_and_capped() {
        let long = format!("  needle\t{}  ", "x".repeat(400));
        let results = search_snapshots(" needle ", &[("s".into(), long.into_bytes())], &[], 0).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].preview.starts_with("needle x"));
        assert!(results[0].preview.chars().count() <= 240);
    }

    #[test]
    fn rejects_empty_and_oversized_queries() {
        assert!(search_snapshots("   ", &[], &[], 10).is_err());
        assert!(search_snapshots(&"x".repeat(257), &[], &[], 10).is_err());
    }

    #[test]
    fn cancellable_search_abandons_a_superseded_scan() {
        let checks = std::cell::Cell::new(0);
        let cancelled = || { checks.set(checks.get() + 1); checks.get() >= 3 };
        let result = search_snapshots_cancellable(
            "needle", &[('s'.to_string(), b"one\ntwo\nneedle\n".to_vec())], &[], 10, &cancelled,
        ).unwrap();
        assert_eq!(result, None);
    }

    /// Independent reimplementation of the pre-refactor algorithm (sanitize +
    /// `lines()` + `to_lowercase().contains` + word-join preview). The fast
    /// path and streaming preview must agree with it on every fixture here.
    fn reference_search(
        query: &str,
        sessions: &[(String, Vec<u8>)],
        names: &[String],
        limit: u16,
    ) -> Vec<SearchResult> {
        let query = validate_query(query).unwrap();
        let needle = query.to_lowercase();
        let wanted: HashSet<&str> = names.iter().map(String::as_str).collect();
        let limit = if limit == 0 { DEFAULT_LIMIT } else { usize::from(limit).min(MAX_LIMIT) };
        let mut ordered: Vec<_> = sessions.iter().collect();
        ordered.sort_by(|a, b| a.0.cmp(&b.0));
        let mut results = Vec::new();
        'sessions: for (name, bytes) in ordered {
            if !wanted.is_empty() && !wanted.contains(name.as_str()) {
                continue;
            }
            for (index, line) in sanitize_scrollback(bytes).lines().enumerate() {
                if line.to_lowercase().contains(&needle) {
                    results.push(SearchResult {
                        name: name.clone(),
                        line: u32::try_from(index + 1).unwrap_or(u32::MAX),
                        preview: line
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                            .chars()
                            .take(MAX_PREVIEW_CHARS)
                            .collect(),
                    });
                    if results.len() == limit {
                        break 'sessions;
                    }
                }
            }
        }
        results
    }

    #[test]
    fn search_matches_reference_on_differential_corpus() {
        let sessions: Vec<(String, Vec<u8>)> = vec![
            ("b-ansi".into(), b"\x1b[1;31mNEEDLE red\x1b[0m plain\nsecond needle line\n".to_vec()),
            ("a-osc".into(), b"\x1b]8;;http://x\x07link needle\x1b]8;;\x07 end\nother\n".to_vec()),
            ("c-kitty".into(), b"\x1b_Ga=T,f=100;QUJD\x1b\\needle after kitty\n".to_vec()),
            ("d-invalid".into(), b"bad \xff needle \xfe bytes\n".to_vec()),
            ("e-unicode".into(), "İSTANBUL needle\nΣΣ needle\nKELVIN K needle\n".as_bytes().to_vec()),
            ("f-crlf".into(), b"first\r\nneedle crlf\r\nlast no newline needle".to_vec()),
            ("g-huge".into(), format!("{}needle tail\n", "x".repeat(50_000)).into_bytes()),
            ("h-empty".into(), Vec::new()),
            ("i-escapes-only".into(), b"\x1b[31m\x1b[0m\n".to_vec()),
        ];
        let queries = [
            "needle", "NEEDLE", "Needle", "istanbul", "İ", "σς", "σσ", "ς", "k", "K",
            "red", "link", "tail", "missing", "a", " ",
        ];
        for query in queries {
            if validate_query(query).is_err() {
                continue;
            }
            for (names, limit) in [
                (Vec::<String>::new(), 0u16),
                (vec!["e-unicode".to_string(), "b-ansi".to_string()], 3),
                (vec!["g-huge".to_string()], 200),
                (vec!["absent".to_string()], 10),
            ] {
                assert_eq!(
                    search_snapshots(query, &sessions, &names, limit).unwrap(),
                    reference_search(query, &sessions, &names, limit),
                    "query={query:?} names={names:?} limit={limit}",
                );
            }
        }
    }

    #[test]
    fn expanded_lowercase_and_final_sigma_keep_old_unicode_behavior() {
        // U+0130 lowercases to "i" + combining dot above (two chars).
        let sessions = [("s".to_string(), "İSTANBUL\n".as_bytes().to_vec())];
        assert_eq!(search_snapshots("İ", &sessions, &[], 10).unwrap().len(), 1);
        assert_eq!(search_snapshots("i̇", &sessions, &[], 10).unwrap().len(), 1);
        assert_eq!(search_snapshots("istanbul", &sessions, &[], 10).unwrap().len(), 0);
        // Final sigma: "ΣΣ".to_lowercase() ends in ς, so "σσ" must NOT match
        // while "σς" must. The ASCII fast path must not paper over this.
        let sessions = [("s".to_string(), "ΣΣ word\n".as_bytes().to_vec())];
        assert_eq!(search_snapshots("σσ", &sessions, &[], 10).unwrap().len(), 0);
        assert_eq!(search_snapshots("σς", &sessions, &[], 10).unwrap().len(), 1);
        assert_eq!(search_snapshots("ς", &sessions, &[], 10).unwrap().len(), 1);
        // Kelvin sign U+212A lowercases to ASCII "k" and matches query "k".
        let sessions = [("s".to_string(), "KELVIN\n".as_bytes().to_vec())];
        assert_eq!(search_snapshots("k", &sessions, &[], 10).unwrap().len(), 1);
    }

    #[test]
    fn ascii_fast_path_matches_reference_with_reused_scratch() {
        // One scratch buffer reused across every call (and pre-filled with
        // stale longer content) must never leak a previous line into the
        // next comparison.
        let cases: Vec<(String, String)> = vec![
            ("needle".into(), "NEEDLE".into()),
            ("needle".into(), "a NeEdLe here".into()),
            ("needle".into(), "needl".into()),
            ("needle".into(), String::new()),
            ("needle".into(), "x".repeat(500)),
            // Near-miss at every offset: quadratic for a window scan,
            // a plain no-hit for `contains`.
            ("aaab".into(), "a".repeat(500)),
            ("aaab".into(), format!("{}aaab", "a".repeat(500))),
            ("aaab".into(), "aaabaaaa".into()),
            ("NEEDLE".into(), "nothing here".into()),
            ("İ".into(), "İSTANBUL".into()),
            ("k".into(), "KELVIN".into()),
            ("σσ".into(), "ΣΣ".into()),
            ("σς".into(), "ΣΣ".into()),
            ("istanbul".into(), "İSTANBUL".into()),
        ];
        let mut scratch = String::from("STALE NEEDLE CONTENT LONGER THAN ANY LINE");
        for (query, line) in &cases {
            let prepared = prepare_search(query, 10).unwrap();
            let expected = line
                .to_lowercase()
                .contains(validate_query(query).unwrap().to_lowercase().as_str());
            assert_eq!(
                line_matches(line, &prepared, &mut scratch),
                expected,
                "query={query:?} line={line:?}",
            );
        }
    }

    #[test]
    fn ascii_no_hit_near_miss_and_short_lines_do_not_match() {
        let near_miss = "a".repeat(10_000);
        let sessions = [(
            "s".to_string(),
            format!("{near_miss}\nshort\nxxxxAAAB\n").into_bytes(),
        )];
        let hits = search_snapshots("aaab", &sessions, &[], 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 3);
        assert_eq!(hits[0].preview, "xxxxAAAB");
    }

    #[test]
    fn sanitize_chunk_boundaries_preserve_state_machine() {
        // Runs interrupted by tab/CR/DEL/NUL and by every escape kind,
        // including an ESC inside a control string that does not end it.
        let bytes =
            b"ab\tcd\ref\x7fg\x00h\x1b[31mi\x1b]osc\x07j\x1bPcan\x1b\\k\x1bXl\x1b_vel\x1b\\m";
        assert_eq!(sanitize_scrollback(bytes), "ab cdefghijkm");
        // Incomplete sequences at EOF swallow only themselves.
        assert_eq!(sanitize_scrollback(b"keep\x1b[31"), "keep");
        assert_eq!(sanitize_scrollback(b"a\x1b]unterminated"), "a");
        assert_eq!(sanitize_scrollback(b"x\x1bPy\x1b"), "x");
        assert_eq!(sanitize_scrollback(b"a\x1b[0mb"), "ab");
        // ESC followed by an ordinary byte consumes that byte.
        assert_eq!(sanitize_scrollback(b"a\x1bzb"), "ab");
    }

    #[test]
    fn query_cannot_match_across_lines_and_last_line_needs_no_newline() {
        let sessions = [("s".to_string(), b"needle\nsplit here".to_vec())];
        assert!(search_snapshots("needle\nsplit", &sessions, &[], 10).unwrap().is_empty());
        let hits = search_snapshots("split", &sessions, &[], 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 2);
    }

    #[test]
    fn line_numbers_count_empty_lines_and_preview_caps_by_chars() {
        let sessions = [("s".to_string(), b"a\n\n\nneedle here\n".to_vec())];
        let hits = search_snapshots("needle", &sessions, &[], 10).unwrap();
        assert_eq!(hits[0].line, 4);

        let long = format!("needle {}", "é".repeat(400));
        let sessions = [("s".to_string(), long.into_bytes())];
        let hits = search_snapshots("needle", &sessions, &[], 10).unwrap();
        assert_eq!(hits[0].preview.chars().count(), MAX_PREVIEW_CHARS);
        assert!(hits[0].preview.starts_with("needle é"));
    }

    #[test]
    fn huge_single_line_finds_late_hit_with_capped_preview() {
        let line = format!("{}needle{}", "x".repeat(100_000), "y".repeat(100_000));
        let sessions = [("s".to_string(), line.into_bytes())];
        let hits = search_snapshots("needle", &sessions, &[], 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 1);
        assert_eq!(hits[0].preview.chars().count(), MAX_PREVIEW_CHARS);
    }

    #[test]
    fn limits_default_to_100_and_cap_at_200() {
        let bytes: Vec<u8> = b"needle\n".repeat(250);
        let sessions = [("s".to_string(), bytes)];
        assert_eq!(search_snapshots("needle", &sessions, &[], 0).unwrap().len(), 100);
        assert_eq!(search_snapshots("needle", &sessions, &[], 1).unwrap().len(), 1);
        assert_eq!(search_snapshots("needle", &sessions, &[], 200).unwrap().len(), 200);
        assert_eq!(search_snapshots("needle", &sessions, &[], 500).unwrap().len(), 200);
        assert_eq!(search_snapshots("needle", &sessions, &[], u16::MAX).unwrap().len(), 200);
    }

    #[test]
    fn query_cap_counts_chars_not_bytes() {
        assert!(validate_query(&"é".repeat(256)).is_ok());
        assert!(validate_query(&"é".repeat(257)).is_err());
        assert!(validate_query("needle").is_ok());
        assert_eq!(validate_query("  needle  ").unwrap(), "needle");
    }

    #[test]
    fn inverted_scope_and_duplicate_scope_names_and_unsorted_sessions() {
        let sessions = vec![
            ("z".to_string(), b"needle z\n".to_vec()),
            ("a".to_string(), b"needle a\n".to_vec()),
            ("m".to_string(), b"needle m\n".to_vec()),
        ];
        // Inverted scope: only the named pane, regardless of input order.
        let hits = search_snapshots("needle", &sessions, &["z".into()], 10).unwrap();
        assert_eq!(hits.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), ["z"]);
        // Duplicate scope entries never duplicate hits; results stay name-sorted.
        let hits = search_snapshots("needle", &sessions, &["z".into(), "a".into(), "a".into()], 10).unwrap();
        assert_eq!(hits.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), ["a", "z"]);
        // Unknown scoped names simply contribute nothing.
        assert!(search_snapshots("needle", &sessions, &["nope".into()], 10).unwrap().is_empty());
    }

    #[test]
    fn crlf_and_bare_cr_are_dropped_before_line_splitting() {
        let sessions = [("s".to_string(), b"one needle\r\ntwo\rneedle\n".to_vec())];
        let hits = search_snapshots("needle", &sessions, &[], 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].line, 1);
        assert_eq!(hits[1].line, 2);
        assert_eq!(hits[1].preview, "twoneedle");
    }

    #[test]
    fn cancellation_between_rings_and_before_first_line() {
        let sessions = vec![
            ("a".to_string(), b"needle a\n".to_vec()),
            ("b".to_string(), b"needle b\n".to_vec()),
        ];
        // Cancelled immediately: no results, even with a hit on line 1.
        let result = search_snapshots_cancellable("needle", &sessions, &[], 10, &|| true).unwrap();
        assert_eq!(result, None);
        // Cancelled after the first ring was scanned: still None, not partial.
        let checks = std::cell::Cell::new(0);
        let cancelled = || { checks.set(checks.get() + 1); checks.get() >= 3 };
        let result = search_snapshots_cancellable("needle", &sessions, &[], 10, &cancelled).unwrap();
        assert_eq!(result, None);
        // Reaching the limit before cancellation fires returns the hits.
        let checks = std::cell::Cell::new(0);
        let cancelled = || { checks.set(checks.get() + 1); checks.get() >= 99 };
        let result = search_snapshots_cancellable("needle", &sessions, &[], 1, &cancelled).unwrap();
        assert_eq!(result.unwrap().len(), 1);
    }

    #[test]
    fn cancellation_releases_scratch_and_next_search_is_clean() {
        let sessions = vec![
            ("a".to_string(), b"one needle\ntwo needle\n".to_vec()),
            ("b".to_string(), b"three needle\n".to_vec()),
        ];
        let result = search_snapshots_cancellable("needle", &sessions, &[], 10, &|| true).unwrap();
        assert_eq!(result, None);
        // No retained scratch or partial state leaks into the next search.
        let hits = search_snapshots("needle", &sessions, &[], 10).unwrap();
        assert_eq!(
            hits.iter().map(|h| (h.name.as_str(), h.line)).collect::<Vec<_>>(),
            [("a", 1), ("a", 2), ("b", 1)],
        );
    }

    #[test]
    fn escape_sequences_at_eof_and_lone_escapes_do_not_hide_text() {
        let sessions = [("s".to_string(), b"needle\x1b".to_vec())];
        assert_eq!(search_snapshots("needle", &sessions, &[], 10).unwrap().len(), 1);
        let sessions = [("s".to_string(), b"\x1b[31".to_vec())];
        assert!(search_snapshots("needle", &sessions, &[], 10).unwrap().is_empty());
        // Unterminated OSC swallows the rest of the ring, as before.
        let sessions = [("s".to_string(), b"kept needle\n\x1b]0;hidden needle".to_vec())];
        let hits = search_snapshots("needle", &sessions, &[], 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 1);
    }

    #[test]
    fn search_equivalence_for_inverted_scope() {
        let sessions = vec![
            ("z".to_string(), b"NEEDLE z\n".to_vec()),
            ("a".to_string(), b"needle a\nneedle a2\n".to_vec()),
        ];
        let all = search_snapshots("needle", &sessions, &[], 10).unwrap();
        let only_z = search_snapshots("needle", &sessions, &["z".into()], 10).unwrap();
        assert_eq!(only_z, all.iter().filter(|h| h.name == "z").cloned().collect::<Vec<_>>());
        let only_a = search_snapshots("needle", &sessions, &["a".into()], 10).unwrap();
        assert_eq!(only_a, all.iter().filter(|h| h.name == "a").cloned().collect::<Vec<_>>());
        assert_eq!(only_a.len() + only_z.len(), all.len());
    }
}
