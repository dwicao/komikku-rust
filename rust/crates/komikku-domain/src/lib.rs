//! Pure domain logic for Komikku, ported from Kotlin.
//!
//! * [parse_chapter_number] is a faithful port of Kotlin
//!   `ChapterRecognition.parseChapterNumber` (domain module), including its
//!   quirks: `ch.` prefix wins over a bare first number when several numbers
//!   are present, volume/version/season tags are stripped before the fallback
//!   search, `extra`/`omake`/`special` postfixes map to 0.99/0.98/0.97 and a
//!   single-letter postfix maps `a..i` to 0.1..0.9. Every case in the Kotlin
//!   `ChapterRecognitionTest` suite is mirrored in the tests below, so the
//!   Rust and Kotlin implementations cannot silently diverge.
//! * [natural_cmp] compares strings chunk-wise so embedded numbers sort by
//!   value (`Ch. 2` before `Ch. 10`), used for chapter/title ordering.
//! * [normalize_title] and [fuzzy_score]/[matches_query] provide the
//!   punctuation-insensitive, typo-tolerant matching used by library search
//!   and duplicate detection.
//!
//! This crate performs no I/O and never panics on malformed input: unknown
//! chapter names parse to `-1.0` (or the caller-provided known number),
//! exactly like the Kotlin original.

use std::cmp::Ordering;
use std::sync::OnceLock;

pub mod binary;
pub mod library_index;

fn number_regex() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"([0-9]+)(\.[0-9]+)?(\.?[a-z]+)?").expect("static pattern")
    })
}

/// Kotlin `basic` pattern with its look-behind `(?<=ch\.)` rewritten as a
/// consuming prefix (the `regex` crate has no look-around). Capture groups
/// stay 1..3 for initial/decimal/alpha, matching the Kotlin groups.
fn basic_regex() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?:ch\.) *([0-9]+)(\.[0-9]+)?(\.?[a-z]+)?")
            .expect("static pattern")
    })
}

fn unwanted_regex() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"\b(?:v|ver|vol|version|volume|season|s)[^a-z]?[0-9]+")
            .expect("static pattern")
    })
}

/// Kotlin `unwantedWhiteSpace` (`\s(?=extra|special|omake)`) rewritten as a
/// manual scan, since the `regex` crate has no look-ahead: a whitespace char
/// directly followed by extra/special/omake is dropped.
fn remove_unwanted_whitespace(name: &str) -> String {
    let bytes = name.as_bytes();
    let mut out = String::with_capacity(name.len());
    let mut index = 0;
    while index < bytes.len() {
        let ch_len = utf8_len(bytes[index]);
        let chunk = &name[index..index + ch_len];
        let rest = &name[index + ch_len..];
        if is_regex_whitespace(chunk)
            && (rest.starts_with("extra") || rest.starts_with("special") || rest.starts_with("omake"))
        {
            index += ch_len;
            continue;
        }
        out.push_str(chunk);
        index += ch_len;
    }
    out
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

fn is_regex_whitespace(chunk: &str) -> bool {
    // Java/Kotlin regex \s (without UNICODE_CHARACTER_CLASS) is ASCII-only.
    matches!(chunk, " " | "\t" | "\n" | "\x0b" | "\x0c" | "\r")
}

fn parse_alpha_postfix(alpha: char) -> f64 {
    // x.a -> x.1, x.b -> x.2, ...
    let number = alpha as u32 - ('a' as u32 - 1);
    if number >= 10 {
        return 0.0;
    }
    number as f64 / 10.0
}

fn check_for_decimal(decimal: Option<&str>, alpha: Option<&str>) -> f64 {
    if let Some(decimal) = decimal.filter(|s| !s.is_empty()) {
        return decimal.parse::<f64>().unwrap_or(0.0);
    }
    if let Some(alpha) = alpha.filter(|s| !s.is_empty()) {
        if alpha.contains("extra") {
            return 0.99;
        }
        if alpha.contains("omake") {
            return 0.98;
        }
        if alpha.contains("special") {
            return 0.97;
        }
        let trimmed = alpha.trim_start_matches('.');
        let mut chars = trimmed.chars();
        if trimmed.chars().count() == 1 {
            if let Some(c) = chars.next() {
                return parse_alpha_postfix(c);
            }
        }
    }
    0.0
}

fn chapter_number_from_captures(captures: &regex::Captures<'_>) -> f64 {
    let initial = captures
        .get(1)
        .and_then(|m| m.as_str().parse::<f64>().ok())
        .unwrap_or(0.0);
    let addition = check_for_decimal(
        captures.get(2).map(|m| m.as_str()),
        captures.get(3).map(|m| m.as_str()),
    );
    initial + addition
}

/// Parses a chapter number from a (possibly messy) chapter name, mirroring
/// Kotlin `ChapterRecognition.parseChapterNumber` exactly:
///
/// * a sane already-known number (`-2.0` sentinel or `> -1.0`) wins as-is,
/// * the manga title is removed and `,`/`-` become `.` before matching,
/// * with several numbers present, volume/version tags are stripped first
///   and a `ch.`-prefixed number wins over a bare one,
/// * nothing parseable yields `known.unwrap_or(-1.0)`.
/// Fast-path version of [parse_chapter_number] accepting an already
/// lower-cased `manga_title_lower`, avoiding repeated title lowercasing
/// and `captures_iter().collect::<Vec<_>>()` allocations in batch syncs.
pub fn parse_chapter_number_with_lower_title(
    manga_title_lower: &str,
    chapter_name: &str,
    chapter_number: Option<f64>,
) -> f64 {
    if let Some(known) = chapter_number {
        if known == -2.0 || known > -1.0 {
            return known;
        }
    }

    let name_lower = if chapter_name.is_ascii() {
        chapter_name.to_ascii_lowercase()
    } else {
        chapter_name.to_lowercase()
    };
    let without_title = if !manga_title_lower.is_empty() && name_lower.contains(manga_title_lower) {
        name_lower.replace(manga_title_lower, "")
    } else {
        name_lower
    };
    let trimmed = without_title.trim();
    let punctuated = if trimmed.contains([',', '-']) {
        let mut s = String::with_capacity(trimmed.len());
        for ch in trimmed.chars() {
            s.push(if ch == ',' || ch == '-' { '.' } else { ch });
        }
        std::borrow::Cow::Owned(s)
    } else {
        std::borrow::Cow::Borrowed(trimmed)
    };
    let cleaned = if punctuated.contains("extra")
        || punctuated.contains("special")
        || punctuated.contains("omake")
    {
        std::borrow::Cow::Owned(remove_unwanted_whitespace(&punctuated))
    } else {
        punctuated
    };

    let mut iter = number_regex().captures_iter(&cleaned);
    let Some(first) = iter.next() else {
        return chapter_number.unwrap_or(-1.0);
    };
    if iter.next().is_some() {
        let name = unwanted_regex().replace_all(&cleaned, "");
        if let Some(captures) = basic_regex().captures(&name) {
            return chapter_number_from_captures(&captures);
        }
        if let Some(captures) = number_regex().captures(&name) {
            return chapter_number_from_captures(&captures);
        }
    }
    chapter_number_from_captures(&first)
}

pub fn parse_chapter_number(
    manga_title: &str,
    chapter_name: &str,
    chapter_number: Option<f64>,
) -> f64 {
    if let Some(known) = chapter_number {
        if known == -2.0 || known > -1.0 {
            return known;
        }
    }
    let title_lower = if manga_title.is_ascii() {
        manga_title.to_ascii_lowercase()
    } else {
        manga_title.to_lowercase()
    };
    parse_chapter_number_with_lower_title(&title_lower, chapter_name, chapter_number)
}

/// Natural (chunk-wise) ordering: runs of ASCII digits compare by numeric
/// value, everything else bytewise. `Ch. 2` sorts before `Ch. 10`, and
/// leading zeros do not affect the numeric comparison.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a_bytes.len() && j < b_bytes.len() {
        let (ca, cb) = (a_bytes[i], b_bytes[j]);
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let a_start = i;
            while i < a_bytes.len() && a_bytes[i].is_ascii_digit() {
                i += 1;
            }
            let b_start = j;
            while j < b_bytes.len() && b_bytes[j].is_ascii_digit() {
                j += 1;
            }
            let a_num = trim_ascii_zeros(&a_bytes[a_start..i]);
            let b_num = trim_ascii_zeros(&b_bytes[b_start..j]);
            match a_num.len().cmp(&b_num.len()).then_with(|| a_num.cmp(b_num)) {
                Ordering::Equal => continue,
                order => return order,
            }
        }
        match ca.cmp(&cb) {
            Ordering::Equal => {
                i += 1;
                j += 1;
            }
            order => return order,
        }
    }
    (a_bytes.len() - i).cmp(&(b_bytes.len() - j))
}

fn trim_ascii_zeros(digits: &[u8]) -> &[u8] {
    let mut start = 0;
    while start + 1 < digits.len() && digits[start] == b'0' {
        start += 1;
    }
    &digits[start..]
}

/// Normalizes a title for equality/fuzzy comparisons: lowercase, punctuation
/// replaced by spaces, whitespace collapsed. Handles EN/ID/Romaji titles the
/// same way on both sides of a comparison.
pub fn normalize_title(title: &str) -> String {
    if title.is_ascii() {
        let mut out = String::with_capacity(title.len());
        let mut last_was_space = true;
        for &b in title.as_bytes() {
            if b.is_ascii_alphanumeric() {
                out.push(b.to_ascii_lowercase() as char);
                last_was_space = false;
            } else if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        }
        if out.ends_with(' ') {
            out.pop();
        }
        return out;
    }
    let mut out = String::with_capacity(title.len());
    let mut last_was_space = true;
    for ch in title.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            last_was_space = false;
        } else if !last_was_space {
            out.push(' ');
            last_was_space = true;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Scores `query` against `target` as a typo-tolerant fuzzy match over
/// normalized text. Returns `None` when the query is not a subsequence of
/// the target; otherwise a score where word-boundary hits weigh more and
/// gaps between hits weigh less. An empty query matches everything with
/// score 0 (filter UIs treat it as "no filter").
pub fn fuzzy_score(query: &str, target: &str) -> Option<i32> {
    let query = normalize_title(query);
    let target = normalize_title(target);
    fuzzy_score_normalized(&query, &target)
}

/// [fuzzy_score] core for inputs that are ALREADY normalized with
/// [normalize_title]: skips re-normalizing (and its allocations) on hot
/// paths like the library index, where titles/search text are
/// normalized once at index time and queried thousands of times.
pub fn fuzzy_score_normalized(query: &str, target: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    // Zero-allocation ASCII fast path (covers most titles/romaji queries).
    if query.is_ascii() && target.is_ascii() {
        let tb = target.as_bytes();
        let mut score: i32 = 0;
        let mut position = 0usize;
        let mut previous_hit: Option<usize> = None;
        for &wanted in query.as_bytes() {
            if wanted == b' ' {
                continue;
            }
            let mut found = None;
            while position < tb.len() {
                let ch = tb[position];
                position += 1;
                if ch == wanted {
                    found = Some(position - 1);
                    break;
                }
            }
            let hit = found?;
            let at_boundary = hit == 0 || tb[hit - 1] == b' ';
            score += if at_boundary { 8 } else { 4 };
            if let Some(previous) = previous_hit {
                let gap = (hit - previous - 1) as i32;
                score -= gap.min(16);
                if gap == 0 {
                    score += 4;
                }
            }
            previous_hit = Some(hit);
        }
        return Some(score);
    }
    // Zero-allocation Unicode streaming path (tracks char index + prev char).
    let mut target_iter = target.chars();
    let mut position = 0usize;
    let mut prev_ch: Option<char> = None;
    let mut score: i32 = 0;
    let mut previous_hit: Option<usize> = None;
    for wanted in query.chars().filter(|c| *c != ' ') {
        let mut found = None;
        for ch in target_iter.by_ref() {
            let hit_idx = position;
            let at_boundary = hit_idx == 0 || prev_ch == Some(' ');
            position += 1;
            prev_ch = Some(ch);
            if ch == wanted {
                found = Some((hit_idx, at_boundary));
                break;
            }
        }
        let (hit, at_boundary) = found?;
        score += if at_boundary { 8 } else { 4 };
        if let Some(previous) = previous_hit {
            let gap = (hit - previous - 1) as i32;
            score -= gap.min(16);
            if gap == 0 {
                score += 4;
            }
        }
        previous_hit = Some(hit);
    }
    Some(score)
}

/// Convenience predicate combining normalized substring matching with the
/// fuzzy subsequence score above.
pub fn matches_query(query: &str, target: &str) -> bool {
    let query = normalize_title(query);
    if query.is_empty() {
        return true;
    }
    if normalize_title(target).contains(&query) {
        return true;
    }
    fuzzy_score_normalized(&query, &normalize_title(target)).is_some()
}

/// Reading progress as a 0.0..=1.0 fraction; `total == 0` means no chapters
/// are known yet and reports 0.0 rather than dividing by zero.
pub fn progress_fraction(read: usize, total: usize) -> f64 {
    if total == 0 {
        return 0.0;
    }
    (read.min(total) as f64) / (total as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_chapter(title: &str, name: &str, expected: f64) {
        assert_eq!(
            parse_chapter_number(title, name, None),
            expected,
            "title={title:?} name={name:?}"
        );
    }

    // Mirrors of every case in Kotlin ChapterRecognitionTest.
    #[test]
    fn chapter_recognition_kotlin_parity() {
        assert_chapter("Mokushiroku Alice", "Mokushiroku Alice Vol.1 Ch.4: Misrepresentation", 4.0);
        assert_chapter("Mokushiroku Alice", "Mokushiroku Alice Vol. 1 Ch. 4: Misrepresentation", 4.0);
        assert_chapter("Mokushiroku Alice", "Mokushiroku Alice Vol.1 Ch.4.1: Misrepresentation", 4.1);
        assert_chapter("Mokushiroku Alice", "Mokushiroku Alice Vol.1 Ch.4.4: Misrepresentation", 4.4);
        assert_chapter("Mokushiroku Alice", "Mokushiroku Alice Vol.1 Ch.4.a: Misrepresentation", 4.1);
        assert_chapter("Mokushiroku Alice", "Mokushiroku Alice Vol.1 Ch.4.b: Misrepresentation", 4.2);
        assert_chapter("Mokushiroku Alice", "Mokushiroku Alice Vol.1 Ch.4.extra: Misrepresentation", 4.99);
        assert_chapter("Bleach", "Bleach 567 Down With Snowwhite", 567.0);
        assert_chapter("Bleach", "Bleach 567.1 Down With Snowwhite", 567.1);
        assert_chapter("Bleach", "Bleach 567.a Down With Snowwhite", 567.1);
        assert_chapter("Bleach", "Bleach 567.b Down With Snowwhite", 567.2);
        assert_chapter("Bleach", "Bleach 567.extra Down With Snowwhite", 567.99);
        assert_chapter("Solanin", "Solanin 028 Vol. 2", 28.0);
        assert_chapter("Solanin", "Solanin 028.1 Vol. 2", 28.1);
        assert_chapter("Solanin", "Solanin 028.a Vol. 2", 28.1);
        assert_chapter("Solanin", "Solanin 028.extra Vol. 2", 28.99);
        assert_chapter("Onepunch-Man", "Onepunch-Man Punch Ver002 028", 28.0);
        assert_chapter("Onepunch-Man", "Onepunch-Man Punch Ver002 028.1", 28.1);
        assert_chapter("Onepunch-Man", "Onepunch-Man Punch Ver002 028.a", 28.1);
        assert_chapter("Onepunch-Man", "Onepunch-Man Punch Ver002 028.extra", 28.99);
        assert_chapter("random", "Vol.1 Ch.5v.2: Alones", 5.0);
        assert_chapter("Ayame 14", "Ayame 14 1 - The summer of 14", 1.0);
        assert_chapter("Ayame 14", "Vol.1 Ch.1: March 25 (First Day Cohabiting)", 1.0);
        assert_chapter("random", "Vol.001 Ch.003: Kaguya Doesn't Know Much", 3.0);
        assert_chapter("Onepunch-Man", "Onepunch-Man Punch Ver002 086 : Creeping Darkness [3]", 86.0);
        assert_chapter("Ansatsu Kyoushitsu", "Ansatsu Kyoushitsu 011v002: Assembly Time", 11.0);
        assert_chapter("Tokyo ESP", "Tokyo ESP 027: Part 002: Chapter 001", 27.0);
        assert_chapter("One-punch Man", "Mag Version 195.5", 195.5);
        assert_chapter("random", "Foo", -1.0);
        assert_chapter("random", "Fairy Tail 404: 00:00", 404.0);
        assert_chapter("random", "Asu No Yoichi 19a", 19.1);
        assert_chapter("Fairy Tail", "Fairy Tail 404.extravol002", 404.99);
        assert_chapter("Fairy Tail", "Fairy Tail 404 extravol002", 404.99);
        assert_chapter("Fairy Tail", "Fairy Tail 404.omakevol002", 404.98);
        assert_chapter("Fairy Tail", "Fairy Tail 404 omakevol002", 404.98);
        assert_chapter("Fairy Tail", "Fairy Tail 404.specialvol002", 404.97);
        assert_chapter("Fairy Tail", "Fairy Tail 404 specialvol002", 404.97);
        assert_chapter("One Piece", "One Piece 300,a", 300.1);
        assert_chapter("One Piece", "One Piece Ch,123,extra", 123.99);
        assert_chapter("One Piece", "One Piece the sunny, goes swimming 024,005", 24.005);
        assert_chapter("Solo Leveling", "ch 122-a", 122.1);
        assert_chapter("Solo Leveling", "Solo Leveling Ch.123-extra", 123.99);
        assert_chapter("Solo Leveling", "Solo Leveling, 024-005", 24.005);
        assert_chapter("Solo Leveling", "Ch.191-200 Read Online", 191.2);
        assert_chapter("D.I.C.E", "D.I.C.E[Season 001] Ep. 007", 7.0);
        assert_chapter("The Gamer", "S3 - Chapter 20", 20.0);
        assert_chapter("One Outs", "One Outs 001", 1.0);
        assert_chapter("The Sister of the Woods with a Thousand Young", "The 1st Night", 1.0);
        assert_chapter("The Sister of the Woods with a Thousand Young", "The 2nd Night", 2.0);
        assert_chapter("The Sister of the Woods with a Thousand Young", "The 3rd Night", 3.0);
        assert_chapter("The Sister of the Woods with a Thousand Young", "The 4th Night", 4.0);
    }

    #[test]
    fn known_number_short_circuits_like_kotlin() {
        assert_eq!(parse_chapter_number("Bleach", "Bleach 999", Some(12.5)), 12.5);
        assert_eq!(parse_chapter_number("Bleach", "Bleach 999", Some(-2.0)), -2.0);
        assert_eq!(parse_chapter_number("Bleach", "Foo", Some(-1.0)), -1.0);
        assert_eq!(parse_chapter_number("Bleach", "Bleach 7", Some(-1.0)), 7.0);
    }

    #[test]
    fn natural_ordering_puts_two_before_ten() {
        assert_eq!(natural_cmp("Ch. 2", "Ch. 10"), Ordering::Less);
        assert_eq!(natural_cmp("Ch. 10", "Ch. 2"), Ordering::Greater);
        assert_eq!(natural_cmp("Ch. 002", "Ch. 2"), Ordering::Equal);
        assert_eq!(natural_cmp("abc", "abc"), Ordering::Equal);
        assert_eq!(natural_cmp("a9b", "a10b"), Ordering::Less);
        assert_eq!(natural_cmp("Vol. 1 Ch. 3", "Vol. 1 Ch. 20"), Ordering::Less);
    }

    #[test]
    fn title_normalization_and_fuzzy_matching() {
        assert_eq!(normalize_title("  Solo-Leveling!  "), "solo leveling");
        assert_eq!(normalize_title("One   Piece"), "one piece");
        assert!(matches_query("solo leveling", "Solo-Leveling!"));
        assert!(matches_query("", "anything"));
        assert!(matches_query("op", "One Piece"));
        assert!(!matches_query("zzz", "One Piece"));
        assert!(fuzzy_score("sololvling", "Solo Leveling").is_some());
        assert!(fuzzy_score("xyz", "Solo Leveling").is_none());
        assert_eq!(fuzzy_score("", "Solo Leveling"), Some(0));
    }

    #[test]
    fn progress_fraction_guards_zero_total() {
        assert_eq!(progress_fraction(0, 0), 0.0);
        assert_eq!(progress_fraction(5, 10), 0.5);
        assert_eq!(progress_fraction(15, 10), 1.0);
    }
}

