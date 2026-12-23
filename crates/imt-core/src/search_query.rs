//! Shared search query parsing (`after:` / `before:` + free text).

use chrono::{DateTime, NaiveDate, TimeZone, Utc};

/// Parsed search string: FTS/text remainder plus optional date bounds.
///
/// Bounds are UTC instants equal to the start of the given **local** calendar day.
/// `after` means `internal_date >= bound`; `before` means `internal_date < bound`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSearchQuery {
    pub text: String,
    pub after: Option<DateTime<Utc>>,
    pub before: Option<DateTime<Utc>>,
}

/// Split `after:` / `before:` operators from free-text. Last duplicate wins; bad values ignored.
///
/// A space after the colon is allowed: `after: 2024-06-15` uses the next token as the value
/// when that token parses as a day bound; otherwise the bare `after:` / `before:` is dropped.
pub fn parse_search_query(input: &str) -> ParsedSearchQuery {
    let mut text_parts = Vec::new();
    let mut after = None;
    let mut before = None;
    let mut tokens = input.split_whitespace().peekable();
    while let Some(tok) = tokens.next() {
        if let Some(rest) = strip_operator(tok, "after:") {
            if let Some(dt) = take_day_bound(rest, &mut tokens) {
                after = Some(dt);
            }
        } else if let Some(rest) = strip_operator(tok, "before:") {
            if let Some(dt) = take_day_bound(rest, &mut tokens) {
                before = Some(dt);
            }
        } else {
            text_parts.push(tok);
        }
    }
    ParsedSearchQuery {
        text: text_parts.join(" "),
        after,
        before,
    }
}

/// Bound from the attached value, or from the next token when the attached value is empty.
fn take_day_bound<'a>(
    attached: &'a str,
    tokens: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>,
) -> Option<DateTime<Utc>> {
    if !attached.is_empty() {
        return parse_day_bound(attached);
    }
    let next = *tokens.peek()?;
    let dt = parse_day_bound(next)?;
    tokens.next();
    Some(dt)
}

fn strip_operator<'a>(tok: &'a str, prefix: &str) -> Option<&'a str> {
    let lower = tok.to_ascii_lowercase();
    if lower.starts_with(prefix) {
        Some(&tok[prefix.len()..])
    } else {
        None
    }
}

fn parse_day_bound(value: &str) -> Option<DateTime<Utc>> {
    if let Ok(d) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return local_midnight(d);
    }
    let lower = value.to_ascii_lowercase();
    let today = chrono::Local::now().date_naive();
    let day = match lower.as_str() {
        "today" => today,
        "yesterday" => today.checked_sub_signed(chrono::Duration::days(1))?,
        _ => {
            let days = parse_relative_days(&lower)?;
            let delta = chrono::Duration::try_days(days)?;
            today.checked_sub_signed(delta)?
        }
    };
    local_midnight(day)
}

/// Relative form is `Nd` only (e.g. `7d`). Bare digits are rejected.
fn parse_relative_days(value: &str) -> Option<i64> {
    let digits = value.strip_suffix('d')?;
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn local_midnight(day: NaiveDate) -> Option<DateTime<Utc>> {
    let naive = day.and_hms_opt(0, 0, 0)?;
    // Prefer `.earliest()` so ambiguous DST midnights still resolve; nonexistent → None (ignored).
    chrono::Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Whether a message's `internal_date` satisfies optional after/before bounds.
pub fn matches_date_bounds(
    internal_date: DateTime<Utc>,
    after: Option<DateTime<Utc>>,
    before: Option<DateTime<Utc>>,
) -> bool {
    if let Some(a) = after {
        if internal_date < a {
            return false;
        }
    }
    if let Some(b) = before {
        if internal_date >= b {
            return false;
        }
    }
    true
}

/// Whether `haystack` matches remaining search text (FTS-like: every whitespace token must appear).
///
/// Empty `text` matches everything (date-only / ignored-operator-only queries).
pub fn matches_search_text(haystack: &str, text: &str) -> bool {
    if text.is_empty() {
        return true;
    }
    let hay = haystack.to_lowercase();
    text.split_whitespace().all(|tok| {
        let t = tok.to_lowercase();
        !t.is_empty() && hay.contains(t.as_str())
    })
}

/// Whether a message matches a parsed search query (date bounds + subject/from/snippet text).
pub fn matches_message(msg: &crate::Message, parsed: &ParsedSearchQuery) -> bool {
    if !matches_date_bounds(msg.internal_date, parsed.after, parsed.before) {
        return false;
    }
    if parsed.text.is_empty() {
        return true;
    }
    let hay = format!(
        "{} {} {}",
        msg.headers.subject,
        msg.headers
            .from
            .iter()
            .map(|a| a.format())
            .collect::<Vec<_>>()
            .join(" "),
        msg.snippet
    );
    matches_search_text(&hay, &parsed.text)
}

/// True when parse left no text and no date bounds (e.g. empty input or only ignored bad tokens).
pub fn is_empty_search(parsed: &ParsedSearchQuery) -> bool {
    parsed.text.is_empty() && parsed.after.is_none() && parsed.before.is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, Local, TimeZone};

    fn local_midnight_utc(year: i32, month: u32, day: u32) -> DateTime<Utc> {
        let naive = NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        Local
            .from_local_datetime(&naive)
            .earliest()
            .expect("local midnight")
            .with_timezone(&Utc)
    }

    #[test]
    fn matches_search_text_requires_every_token() {
        // Given: a haystack with only one of two tokens
        let hay = "Invoice from Alice";

        // When / Then: single token matches; AND of both fails if one is missing
        assert!(matches_search_text(hay, "invoice"));
        assert!(!matches_search_text(hay, "invoice december"));
        assert!(matches_search_text(hay, "alice invoice"));
    }

    #[test]
    fn empty_search_text_matches_anything() {
        assert!(matches_search_text("anything", ""));
    }

    #[test]
    fn after_nope_alone_parses_to_empty_search() {
        // Given / When: only an unparseable date operator
        let parsed = parse_search_query("after:nope");

        // Then: nothing remains to filter on
        assert!(is_empty_search(&parsed));
    }

    #[test]
    fn huge_relative_days_are_ignored_without_panic() {
        // Given / When: an out-of-range Nd token
        let parsed = parse_search_query("after:999999999d invoice");

        // Then: token ignored (no panic); text remains
        assert!(parsed.after.is_none());
        assert_eq!(parsed.text, "invoice");
        assert!(!is_empty_search(&parsed));
    }

    #[test]
    fn bare_digits_without_d_suffix_are_ignored() {
        // Given / When: after:7 (not Nd form)
        let parsed = parse_search_query("after:7");

        // Then: ignored as a bad relative token
        assert!(is_empty_search(&parsed));
    }

    #[test]
    fn relative_nd_form_is_accepted() {
        // Given / When: after:7d
        let parsed = parse_search_query("after:7d");

        // Then: a local-day bound is set
        assert!(parsed.after.is_some());
        assert!(parsed.text.is_empty());
    }

    #[test]
    fn before_yesterday_uses_local_day_start() {
        // Given: local yesterday midnight
        let today = Local::now().date_naive();
        let yesterday = today
            .checked_sub_signed(chrono::Duration::days(1))
            .expect("yesterday in range");
        let expected = local_midnight_utc(yesterday.year(), yesterday.month(), yesterday.day());

        // When: before:yesterday
        let parsed = parse_search_query("before:yesterday");

        // Then: bound is start of local yesterday
        assert_eq!(parsed.before, Some(expected));
    }

    #[test]
    fn after_today_uses_local_day_start() {
        // Given: local today midnight
        let today = Local::now().date_naive();
        let expected = local_midnight_utc(today.year(), today.month(), today.day());

        // When: after:today
        let parsed = parse_search_query("after:today");

        // Then: bound is start of local today
        assert_eq!(parsed.after, Some(expected));
    }

    #[test]
    fn operator_prefix_is_case_insensitive() {
        // Given / When: AFTER:YYYY-MM-DD
        let parsed = parse_search_query("AFTER:2024-06-15");

        // Then: absolute bound applies
        assert_eq!(parsed.after, Some(local_midnight_utc(2024, 6, 15)));
    }

    #[test]
    fn absolute_after_parses_to_local_midnight() {
        // Given / When: after:2024-06-15
        let parsed = parse_search_query("after:2024-06-15");

        // Then: bound is that local calendar day's start
        assert_eq!(parsed.after, Some(local_midnight_utc(2024, 6, 15)));
        assert!(parsed.before.is_none());
    }

    #[test]
    fn after_with_space_before_value_uses_next_token() {
        // Given / When: after: YYYY-MM-DD (space after colon)
        let parsed = parse_search_query("after: 2024-06-15");

        // Then: same bound as after:2024-06-15
        assert_eq!(parsed.after, Some(local_midnight_utc(2024, 6, 15)));
        assert!(parsed.text.is_empty());
    }

    #[test]
    fn bare_after_colon_does_not_consume_non_date_next_token() {
        // Given / When: after: followed by plain text
        let parsed = parse_search_query("after: invoice");

        // Then: operator dropped; next token stays as text
        assert!(parsed.after.is_none());
        assert_eq!(parsed.text, "invoice");
    }
}
