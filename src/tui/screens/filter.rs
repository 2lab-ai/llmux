//! The one filter language of the lists: words, and `field:value` terms.
//!
//! `opus status:5xx took:>10s -kind:subagent "exact words"`. Terms on
//! different fields all have to hold; several values of one field are
//! alternatives (`status:429 status:5xx`); a leading `-` turns a term
//! around. A `word:` that is not a field of the list is plain text, so an
//! address or a time can be typed as it is.

/// One term of a filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Term {
    pub not: bool,
    /// `None` = plain words.
    pub field: Option<&'static str>,
    /// Lower case.
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Filter {
    pub terms: Vec<Term>,
}

impl Filter {
    /// Read `text`; `fields` are the names the list knows.
    pub(crate) fn parse(text: &str, fields: &[&'static str]) -> Filter {
        let terms = split(text)
            .into_iter()
            .filter_map(|(word, quoted)| {
                let (not, word) = match word.strip_prefix('-') {
                    Some(rest) if !quoted && !rest.is_empty() => (true, rest.to_string()),
                    _ => (false, word),
                };
                let field = word
                    .split_once(':')
                    .filter(|_| !quoted)
                    .and_then(|(name, value)| {
                        let field = fields.iter().find(|f| f.eq_ignore_ascii_case(name))?;
                        Some((*field, value.trim_matches('"').to_lowercase()))
                    });
                let (field, value) = match field {
                    Some((field, value)) => (Some(field), value),
                    None => (None, word.to_lowercase()),
                };
                // `status:` while its value is still being typed holds
                // nothing back.
                (!value.is_empty()).then_some(Term { not, field, value })
            })
            .collect();
        Filter { terms }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub(crate) fn names(&self, field: &str) -> bool {
        self.terms.iter().any(|t| t.field == Some(field))
    }

    /// Whether an entry passes; `holds` answers for one field (`None` =
    /// anywhere in its text) and value.
    pub(crate) fn passes(&self, holds: impl Fn(Option<&'static str>, &str) -> bool) -> bool {
        self.terms.iter().enumerate().all(|(i, term)| {
            if term.not {
                return !holds(term.field, &term.value);
            }
            let Some(field) = term.field else {
                return holds(None, &term.value);
            };
            // The first term of a field answers for all of them.
            let same = |t: &&Term| !t.not && t.field == Some(field);
            if self.terms[..i].iter().any(|t| same(&t)) {
                return true;
            }
            self.terms
                .iter()
                .filter(same)
                .any(|t| holds(Some(field), &t.value))
        })
    }
}

/// Words, a quoted stretch as one. The flag says a word began with a quote.
fn split(text: &str) -> Vec<(String, bool)> {
    let mut words = Vec::new();
    let (mut word, mut open, mut quoted) = (String::new(), false, false);
    for c in text.chars() {
        match c {
            '"' => {
                if word.is_empty() && !open {
                    quoted = true;
                } else if !quoted {
                    word.push('"');
                }
                open = !open;
            }
            c if c.is_whitespace() && !open => {
                if !word.is_empty() {
                    words.push((std::mem::take(&mut word), quoted));
                }
                quoted = false;
            }
            c => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push((word, quoted));
    }
    words
}

/// Put `term` into `text`, or take it out when it is there: the one-key
/// filters write the same words a person would.
pub(crate) fn toggled(text: &str, term: &str) -> String {
    let mut words: Vec<&str> = text.split_whitespace().collect();
    match words.iter().position(|w| *w == term) {
        Some(i) => {
            words.remove(i);
        }
        None => words.push(term),
    }
    words.join(" ")
}

/// Whether `text` contains `needle`, which is in lower case, whatever the
/// case of `text`.
pub(crate) fn contains(text: &str, needle: &str) -> bool {
    if text.is_ascii() && needle.is_ascii() {
        let (text, needle) = (text.as_bytes(), needle.as_bytes());
        return needle.is_empty()
            || text
                .windows(needle.len())
                .any(|w| w.eq_ignore_ascii_case(needle));
    }
    text.to_lowercase().contains(needle)
}

/// A number with an optional comparison in front: `>5s`, `<100k`, `>=2`.
/// `unit` turns the text after the comparison into the number. `None` when
/// it is not a number.
pub(crate) fn compares(
    value: &str,
    actual: f64,
    unit: impl Fn(&str) -> Option<f64>,
) -> Option<bool> {
    let (op, rest) = ["<=", ">=", "<", ">", "="]
        .iter()
        .find_map(|op| value.strip_prefix(op).map(|rest| (*op, rest)))
        .unwrap_or((">=", value));
    let limit = unit(rest.trim())?;
    Some(match op {
        "<" => actual < limit,
        "<=" => actual <= limit,
        ">" => actual > limit,
        "=" => (actual - limit).abs() < f64::EPSILON,
        _ => actual >= limit,
    })
}

/// `5`, `5s`, `300ms`, `2m`, `1h` in seconds.
pub(crate) fn seconds(text: &str) -> Option<f64> {
    let split = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let n: f64 = text[..split].parse().ok()?;
    Some(match &text[split..] {
        "" | "s" => n,
        "ms" => n / 1e3,
        "m" => n * 60.0,
        "h" => n * 3_600.0,
        _ => return None,
    })
}

/// `5`, `100k`, `2m`, `$1.5`.
pub(crate) fn amount(text: &str) -> Option<f64> {
    let text = text.trim_start_matches('$');
    let split = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let n: f64 = text[..split].parse().ok()?;
    Some(match &text[split..] {
        "" => n,
        "k" => n * 1e3,
        "m" => n * 1e6,
        "g" => n * 1e9,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIELDS: &[&str] = &["status", "kind"];

    fn passes(filter: &str, status: &str, kind: &str, text: &str) -> bool {
        Filter::parse(filter, FIELDS).passes(|field, value| match field {
            Some("status") => status == value,
            Some("kind") => kind == value,
            _ => contains(text, value),
        })
    }

    #[test]
    fn fields_narrow_and_values_of_one_field_widen() {
        assert!(passes("", "200", "user", "x"));
        assert!(passes("status:429 status:500", "500", "user", "x"));
        assert!(!passes("status:429 status:500", "200", "user", "x"));
        assert!(!passes("status:429 kind:user", "429", "sdk", "x"));
        assert!(!passes("-kind:sdk", "200", "sdk", "x"));
        assert!(passes("-kind:sdk", "200", "user", "x"));
        assert!(passes("Hello wor", "200", "user", "well, hello world"));
        assert!(!passes("hello there", "200", "user", "hello world"));
        assert!(passes("-there", "200", "user", "hello world"));
    }

    #[test]
    fn quotes_keep_words_together_and_unknown_fields_are_text() {
        let f = Filter::parse(r#""hello world" 10:30 status:"429" kind:"#, FIELDS);
        let read: Vec<_> = f
            .terms
            .iter()
            .map(|t| (t.field, t.value.as_str()))
            .collect();
        assert_eq!(
            read,
            vec![
                (None, "hello world"),
                (None, "10:30"),
                (Some("status"), "429"),
            ],
            "a field without its value yet is no term"
        );
    }

    #[test]
    fn hangul_is_searched_like_any_text() {
        assert!(contains("화면을 고쳐줘", "고쳐"));
        assert!(!contains("화면을 고쳐줘", "삭제"));
        assert!(passes("화면", "200", "user", "TUI 화면 개선"));
    }

    #[test]
    fn numbers_compare_with_their_units() {
        assert_eq!(compares(">5s", 6.0, seconds), Some(true));
        assert_eq!(compares("<300ms", 0.2, seconds), Some(true));
        assert_eq!(compares("2m", 119.0, seconds), Some(false), "at least");
        assert_eq!(compares(">100k", 120_000.0, amount), Some(true));
        assert_eq!(compares("<$1", 0.4, amount), Some(true));
        assert_eq!(compares(">soon", 1.0, seconds), None);
    }

    #[test]
    fn a_one_key_filter_comes_and_goes() {
        assert_eq!(toggled("opus", "status:err"), "opus status:err");
        assert_eq!(toggled("opus status:err", "status:err"), "opus");
    }
}
