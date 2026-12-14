//! Stage 2: turn a query into the words that rank and the filters that
//! constrain, using the names stage 1 fills. Plain data, no database, no model.
//!
//! A filter scores nothing. It narrows both arms before fusion, so the keyword
//! arm cannot win on a bare year and the vector arm cannot return a bill of
//! another year. A query the parser cannot structure has no filters, and the
//! plain hybrid path runs unchanged.

use super::synonyms;

/// A day, so a relative date can be resolved without a clock in the parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Date {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

impl Date {
    /// Today on this machine, from the system clock.
    pub fn today() -> Date {
        let days = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64 / 86_400)
            .unwrap_or(0);
        from_days(days)
    }
}

/// Days since 1970-01-01 to a civil date, by the usual era arithmetic.
fn from_days(days: i64) -> Date {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    Date {
        year: (if m <= 2 { y + 1 } else { y }) as i32,
        month: m as u32,
        day: d as u32,
    }
}

/// What a filter constrains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterKind {
    Date,
    Amount,
    DocumentKind,
    Reference,
}

/// One constraint: a label for the reply, and alternatives that satisfy it.
///
/// The alternatives are ORed, and the words inside one alternative are ANDed.
/// `2025-11` can be written `nov 2025`, `2025-11` or `2025年11月`, so it is
/// three alternatives of two words, one word and one word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    pub kind: FilterKind,
    /// What the query said, for `筛选：2026（12 份）`.
    pub label: String,
    pub alternatives: Vec<Vec<String>>,
}

/// A parsed query.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Parsed {
    /// Words that rank: the query's own words, plus a kind word's synonyms so
    /// a Chinese query can reach English text.
    pub ranking: Vec<String>,
    pub filters: Vec<Filter>,
}

impl Parsed {
    /// No filters: the plain hybrid path, unchanged.
    pub fn is_plain(&self) -> bool {
        self.filters.is_empty()
    }
}

/// The words of a query, split on the usual separators.
pub fn words(query: &str) -> Vec<String> {
    query
        .split(is_separator)
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

fn is_separator(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            ',' | '，'
                | '。'
                | '?'
                | '？'
                | '!'
                | '！'
                | '"'
                | '\''
                | '('
                | ')'
                | ':'
                | '：'
                | '；'
                | ';'
                | '、'
        )
}

/// Parse a query at a fixed date. The date is a parameter so a test can ask
/// for a clock instead of reading one.
pub fn parse(query: &str, today: Date) -> Parsed {
    let mut parsed = Parsed::default();
    let mut date: Option<Filter> = None;
    let mut amount: Option<Filter> = None;
    let mut reference: Option<Filter> = None;

    for word in words(query) {
        let lower = word.to_lowercase();
        if let Some(filter) = as_date(&lower, today) {
            date = date.or(Some(filter));
            continue;
        }
        if let Some(filter) = as_amount(&lower) {
            amount = amount.or(Some(filter));
            continue;
        }
        if let Some(filter) = as_reference(&lower) {
            reference = reference.or(Some(filter));
            continue;
        }
        parsed.ranking.push(lower);
    }

    // A kind word names a kind and brings the words its documents use.
    let lower_query = query.to_lowercase();
    for entry in synonyms::KINDS {
        let Some(word) = entry
            .words
            .iter()
            .find(|word| synonyms::matches_word(&lower_query, word))
        else {
            continue;
        };
        for synonym in entry.synonyms {
            let synonym = synonym.to_lowercase();
            if !parsed.ranking.contains(&synonym) {
                parsed.ranking.push(synonym);
            }
        }
        let filter = Filter {
            kind: FilterKind::DocumentKind,
            label: word.to_string(),
            alternatives: entry
                .synonyms
                .iter()
                .map(|synonym| vec![synonym.to_lowercase()])
                .collect(),
        };
        if !parsed.filters.iter().any(|f| f.label == filter.label) {
            parsed.filters.push(filter);
        }
    }

    // A year reads first in the reply, then the kind, then a number.
    if let Some(filter) = date {
        parsed.filters.insert(0, filter);
    }
    if let Some(filter) = amount {
        parsed.filters.push(filter);
    }
    if let Some(filter) = reference {
        parsed.filters.push(filter);
    }
    parsed
}

/// A year, a month, or a relative month: `2026`, `2025-11`, `11/2025`,
/// `2026年11月`, `去年十一月`, `今年`, `last november`.
fn as_date(word: &str, today: Date) -> Option<Filter> {
    let chars: Vec<char> = word.chars().collect();
    // A bare year.
    if chars.len() == 4 && chars.iter().all(char::is_ascii_digit) {
        let year: i32 = word.parse().ok()?;
        if (1900..=2099).contains(&year) {
            return Some(year_filter(year, word));
        }
        return None;
    }
    // `2026年`, `2025年11月`, `2026年11月9日`, and a year inside a run:
    // `2026年水费单`.
    if let Some(at) = chars.iter().position(|c| *c == '年') {
        if at >= 4 {
            let digits: String = chars[at - 4..at].iter().collect();
            if let Ok(year) = digits.parse::<i32>() {
                let rest: String = chars[at + 1..].iter().collect();
                let month = rest
                    .split('月')
                    .next()
                    .filter(|digits| !digits.is_empty())
                    .and_then(|digits| digits.parse::<u32>().ok());
                return match month {
                    Some(month) if (1..=12).contains(&month) => {
                        Some(month_filter(year, month, word))
                    }
                    _ => Some(year_filter(year, word)),
                };
            }
        }
    }
    // `2025-11`, `2025/11`, `11/2025`.
    for separator in ['-', '/'] {
        if let Some((left, right)) = word.split_once(separator) {
            let (year, month) = if left.len() == 4 {
                (left.parse::<i32>().ok()?, right.parse::<u32>().ok()?)
            } else if right.len() == 4 {
                (right.parse::<i32>().ok()?, left.parse::<u32>().ok()?)
            } else {
                return None;
            };
            if (1900..=2099).contains(&year) && (1..=12).contains(&month) {
                return Some(month_filter(year, month, word));
            }
            return None;
        }
    }
    // A relative year, or a relative month, anywhere in a run: `去年`,
    // `去年十一月`, `今年的水费`.
    for (prefix, offset) in [("去年", -1), ("今年", 0), ("明年", 1)] {
        if let Some(at) = word.find(prefix) {
            let year = today.year + offset;
            let rest = &word[at + prefix.len()..];
            if let Some(month) = chinese_month(&rest[..rest.len().min(6)]) {
                return Some(month_filter(year, month, word));
            }
            if rest.chars().next().is_none_or(|c| !c.is_ascii_digit()) {
                return Some(year_filter(year, word));
            }
        }
    }
    // `last november`, `november 2025`.
    let names = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    for (index, name) in names.iter().enumerate() {
        let short = &name[..3];
        let is_month = word.split_whitespace().any(|part| {
            part == *name || part == short || (part.len() == 3 && name.starts_with(part))
        });
        if !is_month {
            continue;
        }
        let year = word
            .split_whitespace()
            .find_map(|part| part.parse::<i32>().ok())
            .unwrap_or_else(|| {
                if word.starts_with("last") {
                    today.year - 1
                } else {
                    today.year
                }
            });
        return Some(month_filter(year, index as u32 + 1, word));
    }
    None
}

fn chinese_month(text: &str) -> Option<u32> {
    let numbers = [
        "一", "二", "三", "四", "五", "六", "七", "八", "九", "十", "十一", "十二",
    ];
    let text = text.trim_end_matches('月');
    numbers
        .iter()
        .position(|number| *number == text)
        .map(|index| index as u32 + 1)
}

fn year_filter(year: i32, label: &str) -> Filter {
    Filter {
        kind: FilterKind::Date,
        label: label.to_string(),
        alternatives: vec![vec![year.to_string()]],
    }
}

fn month_filter(year: i32, month: u32, label: &str) -> Filter {
    let short = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ][(month - 1) as usize];
    let chinese = [
        "一", "二", "三", "四", "五", "六", "七", "八", "九", "十", "十一", "十二",
    ][(month - 1) as usize];
    let year = year.to_string();
    Filter {
        kind: FilterKind::Date,
        label: label.to_string(),
        alternatives: vec![
            // `19 November 2026`, `Nov 2026`.
            vec![year.clone(), short.to_string()],
            // `2025-11`.
            vec![format!("{year}-{month:02}")],
            // `11/2025`.
            vec![format!("{month:02}/{year}")],
            // `2025年11月`.
            vec![format!("{year}年{chinese}月")],
        ],
    }
}

/// `$900`, `900元`, `USD 900`. Stage 1 will compare the number in
/// `document_meta`; until then the value must appear in the document.
fn as_amount(word: &str) -> Option<Filter> {
    let cleaned: String = word
        .chars()
        .filter(|c| !matches!(c, '$' | '元' | '圓' | '圆' | ','))
        .collect();
    let cleaned = cleaned.strip_prefix("nzd").unwrap_or(&cleaned);
    let cleaned = cleaned.strip_prefix("usd").unwrap_or(cleaned);
    let mut marker = false;
    for currency in ["$", "元", "圓", "圆", "nzd", "usd"] {
        if word.contains(currency) {
            marker = true;
        }
    }
    if !marker {
        return None;
    }
    let value: f64 = cleaned.parse().ok()?;
    let mut forms = vec![format!("{value}")];
    if value.fract() == 0.0 {
        forms.push(format!("{value:.2}"));
    }
    forms.sort_by_key(|form| form.len());
    forms.dedup();
    Some(Filter {
        kind: FilterKind::Amount,
        label: word.to_string(),
        alternatives: forms.into_iter().map(|form| vec![form]).collect(),
    })
}

/// A bare number of four digits or more that is not a year: an account or
/// invoice number. Three digits or fewer is a house number or an ordinal, and
/// it stays out of both lists.
fn as_reference(word: &str) -> Option<Filter> {
    if word.len() < 4 || !word.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(Filter {
        kind: FilterKind::Reference,
        label: word.to_string(),
        alternatives: vec![vec![word.to_string()]],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn today() -> Date {
        Date {
            year: 2026,
            month: 12,
            day: 11,
        }
    }

    #[test]
    fn a_year_is_a_filter_and_never_a_ranking_word() {
        let parsed = parse("水费单 2026", today());
        assert!(!parsed.ranking.iter().any(|word| word == "2026"));
        assert_eq!(parsed.filters[0].kind, FilterKind::Date);
        assert_eq!(parsed.filters[0].label, "2026");
        assert_eq!(parsed.filters[0].alternatives, vec![vec!["2026"]]);
    }

    #[test]
    fn a_kind_word_brings_its_documents_words() {
        let parsed = parse("水费单 2026", today());
        assert!(parsed.ranking.contains(&"watercare".to_string()));
        assert!(parsed.ranking.contains(&"water bill".to_string()));
        let kind = parsed
            .filters
            .iter()
            .find(|filter| filter.kind == FilterKind::DocumentKind)
            .unwrap();
        assert_eq!(kind.label, "水费");
        assert!(kind.alternatives.contains(&vec!["watercare".to_string()]));
    }

    #[test]
    fn a_month_wherever_it_is_written() {
        for query in ["2025-11", "11/2025", "2025年11月", "去年十一月"] {
            let parsed = parse(query, today());
            let filter = &parsed.filters[0];
            assert_eq!(filter.kind, FilterKind::Date, "{query}");
            assert!(
                filter
                    .alternatives
                    .contains(&vec!["2025".to_string(), "nov".to_string()]),
                "{query}: {:?}",
                filter.alternatives
            );
            assert!(
                filter
                    .alternatives
                    .contains(&vec!["2025年十一月".to_string()])
                    || filter
                        .alternatives
                        .contains(&vec!["2025年11月".to_string()]),
                "{query}: {:?}",
                filter.alternatives
            );
        }
    }

    #[test]
    fn a_relative_year_comes_from_the_clock_it_is_given() {
        for query in ["去年", "去年的水费", "去年的水费单"] {
            let parsed = parse(query, today());
            assert_eq!(
                parsed.filters[0].alternatives,
                vec![vec!["2025"]],
                "{query}"
            );
        }
    }

    #[test]
    fn a_year_inside_a_run_is_still_a_filter() {
        let parsed = parse("2026年水费单", today());
        assert!(parsed.ranking.iter().any(|word| word == "watercare"));
        assert_eq!(parsed.filters[0].label, "2026年水费单");
        assert_eq!(parsed.filters[0].alternatives, vec![vec!["2026"]]);
    }

    #[test]
    fn a_long_number_is_a_reference_and_a_short_one_is_neither() {
        let parsed = parse("4021876", today());
        assert!(!parsed.is_plain());
        assert_eq!(parsed.filters[0].kind, FilterKind::Reference);
        assert!(parsed.ranking.is_empty());

        let parsed = parse("86 Woodglen Road", today());
        assert!(parsed.is_plain(), "{parsed:?}");
        assert!(parsed.ranking.contains(&"86".to_string()));
    }

    #[test]
    fn a_number_inside_a_longer_token_still_ranks() {
        let parsed = parse("2026 IR3", today());
        assert_eq!(parsed.filters.len(), 1, "{parsed:?}");
        assert!(parsed.ranking.contains(&"ir3".to_string()));
        assert!(!parsed.ranking.contains(&"2026".to_string()));

        let parsed = parse("4021876-03", today());
        assert!(parsed.is_plain(), "{parsed:?}");
        assert!(parsed.ranking.contains(&"4021876-03".to_string()));
    }

    #[test]
    fn an_amount_is_its_own_filter() {
        let parsed = parse("water $900", today());
        let amount = parsed
            .filters
            .iter()
            .find(|filter| filter.kind == FilterKind::Amount)
            .unwrap();
        assert_eq!(amount.label, "$900");
        assert!(amount.alternatives.contains(&vec!["900".to_string()]));
        assert!(amount.alternatives.contains(&vec!["900.00".to_string()]));
    }

    #[test]
    fn a_plain_query_has_no_filters_and_keeps_its_words() {
        let parsed = parse("木材厂", today());
        assert!(parsed.is_plain());
        assert_eq!(parsed.ranking, vec!["木材厂"]);
    }

    #[test]
    fn a_query_of_nothing_but_a_year_ranks_nothing() {
        let parsed = parse("2026", today());
        assert!(parsed.ranking.is_empty());
        assert_eq!(parsed.filters.len(), 1);
    }
}
