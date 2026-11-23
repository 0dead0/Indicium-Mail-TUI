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
pub fn parse_search_query(input: &str) -> ParsedSearchQuery {
    let mut text_parts = Vec::new();
    let mut after = None;
    let mut before = None;
    for tok in input.split_whitespace() {
        if let Some(rest) = strip_operator(tok, "after:") {
            if let Some(dt) = parse_day_bound(rest) {
                after = Some(dt);
            }
        } else if let Some(rest) = strip_operator(tok, "before:") {
            if let Some(dt) = parse_day_bound(rest) {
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
        "yesterday" => today - chrono::Duration::days(1),
        _ => {
            let days = parse_relative_days(&lower)?;
            today - chrono::Duration::days(days)
        }
    };
    local_midnight(day)
}

fn parse_relative_days(value: &str) -> Option<i64> {
    let digits = value.strip_suffix('d').unwrap_or(value);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn local_midnight(day: NaiveDate) -> Option<DateTime<Utc>> {
    let naive = day.and_hms_opt(0, 0, 0)?;
    chrono::Local
        .from_local_datetime(&naive)
        .single()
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
