//! Filter expression parsing/evaluation and search matching.
//!
//! Filter syntax: space-separated clauses, AND-combined. Each clause is
//! `field OP value` with OP one of `=`, `!=`, `>`, `<`, `>=`, `<=`, `~`
//! (regex). Comparisons attempt numeric coercion (f64) first, falling back
//! to string comparison.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use anyhow::{bail, Result};
use regex::{Regex, RegexBuilder};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Eq,
    Ne,
    Gt,
    Lt,
    Ge,
    Le,
    Regex,
}

#[derive(Debug, Clone)]
pub struct Clause {
    pub field: String,
    pub op: Op,
    pub value: String,
    regex: Option<Regex>,
}

/// Parse a whole filter expression into AND-combined clauses.
pub fn parse_filter(input: &str) -> Result<Vec<Clause>> {
    input.split_whitespace().map(parse_clause).collect()
}

fn parse_clause(token: &str) -> Result<Clause> {
    const OPS: [(&str, Op); 7] = [
        ("!=", Op::Ne),
        (">=", Op::Ge),
        ("<=", Op::Le),
        ("=", Op::Eq),
        (">", Op::Gt),
        ("<", Op::Lt),
        ("~", Op::Regex),
    ];
    // Pick the operator that appears earliest; on ties prefer the longer
    // symbol (so `>=` wins over `>` and `=`).
    let mut best: Option<(usize, &str, Op)> = None;
    for (sym, op) in OPS {
        if let Some(idx) = token.find(sym) {
            let better = match best {
                None => true,
                Some((bidx, bsym, _)) => idx < bidx || (idx == bidx && sym.len() > bsym.len()),
            };
            if better {
                best = Some((idx, sym, op));
            }
        }
    }
    let Some((idx, sym, op)) = best else {
        bail!("clause '{token}' has no operator (expected =, !=, >, <, >=, <=, ~)");
    };
    let field = token[..idx].trim();
    let value = token[idx + sym.len()..].trim();
    if field.is_empty() {
        bail!("clause '{token}' is missing a field name");
    }
    if value.is_empty() {
        bail!("clause '{token}' is missing a value");
    }
    let regex = if op == Op::Regex {
        Some(Regex::new(value).map_err(|e| anyhow::anyhow!("bad regex '{value}': {e}"))?)
    } else {
        None
    };
    Ok(Clause {
        field: field.to_string(),
        op,
        value: value.to_string(),
        regex,
    })
}

/// Render a JSON value the way filter/search/sort see it:
/// strings unquoted, everything else compact JSON.
pub fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn is_grouping_char(c: char) -> bool {
    // regular / no-break / narrow no-break space, apostrophe, underscore
    matches!(c, ' ' | '\u{a0}' | '\u{202f}' | '\'' | '_')
}

/// Extract a numeric value from a string that may contain currency symbols,
/// unit suffixes and grouping separators:
///   "1 000 $" -> 1000, "239129 EURO" -> 239129, "$1,234.56" -> 1234.56,
///   "1.234,56 \u{20ac}" -> 1234.56, "1'000'000" -> 1e6, "-$5,000" -> -5000.
/// Returns `None` when the string contains no digits.
pub fn fuzzy_number(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    // Fast path: plain numbers (also covers scientific notation).
    if let Ok(n) = t.parse::<f64>() {
        return Some(n);
    }

    let chars: Vec<char> = t.chars().collect();
    let first = chars.iter().position(|c| c.is_ascii_digit())?;
    let negative = chars[..first].contains(&'-');

    // Collect the numeric token: digits plus separators.
    let mut end = first;
    while end < chars.len() {
        let c = chars[end];
        if c.is_ascii_digit() || c == '.' || c == ',' || is_grouping_char(c) {
            end += 1;
        } else {
            break;
        }
    }
    let token: String = chars[first..end].iter().collect();
    let token = token.trim_end_matches(|c: char| !c.is_ascii_digit());
    let cleaned: String = token.chars().filter(|c| !is_grouping_char(*c)).collect();

    // Disambiguate '.' vs ',' as decimal/grouping separators.
    let n_dots = cleaned.matches('.').count();
    let n_commas = cleaned.matches(',').count();
    let normalized: String = match (n_dots, n_commas) {
        (0, 0) => cleaned,
        // Only dots: one dot = decimal point; several = grouping ("1.234.567").
        (1, 0) => cleaned,
        (_, 0) => cleaned.chars().filter(|c| *c != '.').collect(),
        // Only commas: "1,234" (3 trailing digits) = grouping, "1,5" = decimal.
        (0, 1) => {
            let after = cleaned.split(',').nth(1).unwrap_or("");
            if after.len() == 3 {
                cleaned.replace(',', "")
            } else {
                cleaned.replace(',', ".")
            }
        }
        (0, _) => cleaned.replace(',', ""),
        // Both: whichever comes last is the decimal separator.
        (_, _) => {
            let dec = if cleaned.rfind(',') > cleaned.rfind('.') {
                ','
            } else {
                '.'
            };
            let grp = if dec == ',' { '.' } else { ',' };
            let no_grp: String = cleaned.chars().filter(|c| *c != grp).collect();
            // Keep only the last `dec` as the decimal point.
            match no_grp.rfind(dec) {
                Some(pos) => {
                    let (int, frac) = no_grp.split_at(pos);
                    format!("{}.{}", int.replace(dec, ""), &frac[dec.len_utf8()..])
                }
                None => no_grp,
            }
        }
    };
    let n: f64 = normalized.parse().ok()?;
    Some(if negative { -n } else { n })
}

/// A comparable sort key: numbers (including numbers embedded in noisy
/// strings) sort numerically and before plain strings.
#[derive(Debug, Clone, PartialEq)]
pub enum SortKey {
    Num(f64),
    Str(String),
}

impl SortKey {
    pub fn compare(&self, other: &SortKey) -> Ordering {
        match (self, other) {
            (SortKey::Num(a), SortKey::Num(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
            (SortKey::Str(a), SortKey::Str(b)) => a.cmp(b),
            (SortKey::Num(_), SortKey::Str(_)) => Ordering::Less,
            (SortKey::Str(_), SortKey::Num(_)) => Ordering::Greater,
        }
    }
}

/// Sort key for a JSON value:
/// - JSON `null` returns `None`, so it sorts last together with missing fields
/// - numbers, and strings that contain a number ("1 000 $", "239129 EURO"),
///   sort numerically
/// - everything else sorts by its string form
pub fn sort_key(v: &Value) -> Option<SortKey> {
    match v {
        Value::Null => None,
        Value::Number(n) => Some(SortKey::Num(n.as_f64().unwrap_or(0.0))),
        Value::String(s) => Some(match fuzzy_number(s) {
            Some(n) => SortKey::Num(n),
            None => SortKey::Str(s.clone()),
        }),
        other => Some(SortKey::Str(other.to_string())),
    }
}

/// Numeric-first comparison: if both sides contain a number (possibly inside
/// a noisy string like "1 000 $"), compare numerically, otherwise compare as
/// strings.
pub fn coerce_compare(a: &str, b: &str) -> Ordering {
    match (fuzzy_number(a), fuzzy_number(b)) {
        (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
        _ => a.cmp(b),
    }
}

impl Clause {
    /// Evaluate this clause against a flattened record.
    /// A missing field fails every clause except `!=`, which succeeds
    /// (absent implies "not equal to the given value"). JSON `null` matches
    /// `field=null` / `field!=x` / regex, but never range comparisons.
    pub fn matches(&self, flat: &BTreeMap<String, Value>) -> bool {
        let Some(v) = flat.get(&self.field) else {
            return self.op == Op::Ne;
        };
        if v.is_null() {
            return match self.op {
                Op::Eq => self.value == "null",
                Op::Ne => self.value != "null",
                Op::Regex => self
                    .regex
                    .as_ref()
                    .map(|re| re.is_match("null"))
                    .unwrap_or(false),
                _ => false, // null never satisfies >, <, >=, <=
            };
        }
        let actual = value_to_string(v);
        match self.op {
            Op::Regex => self
                .regex
                .as_ref()
                .map(|re| re.is_match(&actual))
                .unwrap_or(false),
            Op::Eq => coerce_compare(&actual, &self.value) == Ordering::Equal,
            Op::Ne => coerce_compare(&actual, &self.value) != Ordering::Equal,
            Op::Gt => coerce_compare(&actual, &self.value) == Ordering::Greater,
            Op::Lt => coerce_compare(&actual, &self.value) == Ordering::Less,
            Op::Ge => coerce_compare(&actual, &self.value) != Ordering::Less,
            Op::Le => coerce_compare(&actual, &self.value) != Ordering::Greater,
        }
    }
}

/// All clauses must match (AND).
pub fn matches_all(clauses: &[Clause], flat: &BTreeMap<String, Value>) -> bool {
    clauses.iter().all(|c| c.matches(flat))
}

/// Compiled search query.
pub enum SearchMode {
    /// Lowercased needle for case-insensitive substring search.
    Substring(String),
    /// Case-insensitive regex (input prefixed with `re:`).
    Regex(Regex),
}

/// Compile a search query. Empty/whitespace input means "no search".
pub fn build_search(query: &str) -> Result<Option<SearchMode>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(None);
    }
    if let Some(pat) = q.strip_prefix("re:") {
        if pat.is_empty() {
            return Ok(None);
        }
        let re = RegexBuilder::new(pat)
            .case_insensitive(true)
            .build()
            .map_err(|e| anyhow::anyhow!("bad search regex: {e}"))?;
        Ok(Some(SearchMode::Regex(re)))
    } else {
        Ok(Some(SearchMode::Substring(q.to_lowercase())))
    }
}

/// True if any of the given columns of the record matches the search.
pub fn record_matches_search(
    flat: &BTreeMap<String, Value>,
    columns: &[String],
    mode: &SearchMode,
) -> bool {
    columns.iter().filter_map(|c| flat.get(c)).any(|v| {
        let s = value_to_string(v);
        match mode {
            SearchMode::Substring(q) => s.to_lowercase().contains(q),
            SearchMode::Regex(re) => re.is_match(&s),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn flat(v: serde_json::Value) -> BTreeMap<String, Value> {
        crate::data::flatten(&v)
    }

    #[test]
    fn parse_all_operators() {
        let cases = [
            ("a=1", Op::Eq),
            ("a!=1", Op::Ne),
            ("a>1", Op::Gt),
            ("a<1", Op::Lt),
            ("a>=1", Op::Ge),
            ("a<=1", Op::Le),
            ("a~^x", Op::Regex),
        ];
        for (input, op) in cases {
            let c = &parse_filter(input).unwrap()[0];
            assert_eq!(c.op, op, "input {input}");
            assert_eq!(c.field, "a");
        }
    }

    #[test]
    fn parse_multi_clause_and_values() {
        let cs = parse_filter("status=error user.score>=3").unwrap();
        assert_eq!(cs.len(), 2);
        assert_eq!(cs[0].field, "status");
        assert_eq!(cs[0].value, "error");
        assert_eq!(cs[1].field, "user.score");
        assert_eq!(cs[1].op, Op::Ge);
        assert_eq!(cs[1].value, "3");
    }

    #[test]
    fn parse_errors() {
        assert!(parse_filter("noop").is_err());
        assert!(parse_filter("=value").is_err());
        assert!(parse_filter("field=").is_err());
        assert!(parse_filter("a~[bad").is_err());
    }

    #[test]
    fn numeric_coercion_beats_string_compare() {
        let r = flat(json!({"score": 10}));
        // string compare would say "10" < "3"; numeric must win
        assert!(matches_all(&parse_filter("score>3").unwrap(), &r));
        assert!(!matches_all(&parse_filter("score<3").unwrap(), &r));
        assert!(matches_all(&parse_filter("score=10.0").unwrap(), &r));
    }

    #[test]
    fn string_fallback_compare() {
        let r = flat(json!({"name": "banana"}));
        assert!(matches_all(&parse_filter("name>apple").unwrap(), &r));
        assert!(matches_all(&parse_filter("name!=apple").unwrap(), &r));
    }

    #[test]
    fn regex_clause() {
        let r = flat(json!({"msg": "connection timeout after 30s"}));
        assert!(matches_all(&parse_filter("msg~time.ut").unwrap(), &r));
        assert!(!matches_all(&parse_filter("msg~^timeout").unwrap(), &r));
    }

    #[test]
    fn nested_paths_and_missing_fields() {
        let r = flat(json!({"user": {"id": 7}}));
        assert!(matches_all(&parse_filter("user.id=7").unwrap(), &r));
        // missing field: fails everything except !=
        assert!(!matches_all(&parse_filter("ghost=1").unwrap(), &r));
        assert!(matches_all(&parse_filter("ghost!=1").unwrap(), &r));
    }

    #[test]
    fn and_combination() {
        let r = flat(json!({"a": 1, "b": "x"}));
        assert!(matches_all(&parse_filter("a=1 b=x").unwrap(), &r));
        assert!(!matches_all(&parse_filter("a=1 b=y").unwrap(), &r));
    }

    #[test]
    fn search_substring_case_insensitive() {
        let r = flat(json!({"msg": "Hello World", "other": 5}));
        let cols = vec!["msg".to_string()];
        let m = build_search("wORLd").unwrap().unwrap();
        assert!(record_matches_search(&r, &cols, &m));
        let m = build_search("mars").unwrap().unwrap();
        assert!(!record_matches_search(&r, &cols, &m));
        // only visible columns are searched
        let m = build_search("5").unwrap().unwrap();
        assert!(!record_matches_search(&r, &cols, &m));
    }

    #[test]
    fn search_regex_mode() {
        let r = flat(json!({"msg": "Error 404"}));
        let cols = vec!["msg".to_string()];
        let m = build_search("re:error \\d+").unwrap().unwrap();
        assert!(record_matches_search(&r, &cols, &m));
        assert!(build_search("re:[bad").is_err());
        assert!(build_search("   ").unwrap().is_none());
    }

    #[test]
    fn fuzzy_number_parsing() {
        assert_eq!(fuzzy_number("1 000 $"), Some(1000.0));
        assert_eq!(fuzzy_number("239129 EURO"), Some(239129.0));
        assert_eq!(fuzzy_number("$1,234.56"), Some(1234.56));
        assert_eq!(fuzzy_number("1.234,56 \u{20ac}"), Some(1234.56));
        assert_eq!(fuzzy_number("1'000'000"), Some(1_000_000.0));
        assert_eq!(fuzzy_number("-$5,000"), Some(-5000.0));
        assert_eq!(fuzzy_number("1\u{a0}000"), Some(1000.0)); // no-break space
        assert_eq!(fuzzy_number("2.5"), Some(2.5));
        assert_eq!(fuzzy_number("-2e3"), Some(-2000.0));
        assert_eq!(fuzzy_number("1,5"), Some(1.5)); // decimal comma
        assert_eq!(fuzzy_number("1,234"), Some(1234.0)); // grouping comma
        assert_eq!(fuzzy_number("1.234.567"), Some(1_234_567.0)); // grouping dots
        assert_eq!(fuzzy_number("12%"), Some(12.0));
        assert_eq!(fuzzy_number("abc"), None);
        assert_eq!(fuzzy_number(""), None);
        assert_eq!(fuzzy_number("N/A"), None);
    }

    #[test]
    fn filter_compares_noisy_numeric_strings() {
        let r = flat(json!({"price": "1 500 $"}));
        assert!(matches_all(&parse_filter("price>1000").unwrap(), &r));
        assert!(!matches_all(&parse_filter("price>2000").unwrap(), &r));
        assert!(matches_all(&parse_filter("price=1500").unwrap(), &r));
        let r = flat(json!({"price": "239129 EURO"}));
        assert!(matches_all(&parse_filter("price>=239129").unwrap(), &r));
        assert!(matches_all(&parse_filter("price<240000").unwrap(), &r));
    }

    #[test]
    fn null_values_in_filters() {
        let r = flat(json!({"price": null}));
        assert!(matches_all(&parse_filter("price=null").unwrap(), &r));
        assert!(!matches_all(&parse_filter("price!=null").unwrap(), &r));
        // null never satisfies numeric range clauses
        assert!(!matches_all(&parse_filter("price>0").unwrap(), &r));
    }

    #[test]
    fn sort_key_classification() {
        assert_eq!(sort_key(&json!(null)), None, "null sorts like missing");
        assert_eq!(sort_key(&json!(5)), Some(SortKey::Num(5.0)));
        assert_eq!(sort_key(&json!("1 000 $")), Some(SortKey::Num(1000.0)));
        assert_eq!(
            sort_key(&json!("hello")),
            Some(SortKey::Str("hello".into()))
        );
        // numbers sort before plain strings
        assert_eq!(
            SortKey::Num(2.0).compare(&SortKey::Str("a".into())),
            Ordering::Less
        );
        assert_eq!(
            SortKey::Num(500.0).compare(&SortKey::Num(1000.0)),
            Ordering::Less
        );
    }
}
