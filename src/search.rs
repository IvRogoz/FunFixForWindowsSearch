use ratatui::style::Color;

use crate::SearchItem;

pub(crate) struct SearchQuery {
    expr: SearchExpr,
    scratch: Vec<char>,
}

enum SearchExpr {
    Single(Term),
    Or(Vec<Vec<Term>>),
}

enum Term {
    Plain(String),
    Wildcard(Vec<char>),
}

impl Term {
    fn compile(text: String) -> Self {
        if text.contains(['*', '?']) {
            Self::Wildcard(text.chars().collect())
        } else {
            Self::Plain(text)
        }
    }

    fn matches(&self, path: &str, scratch: &mut Vec<char>) -> bool {
        match self {
            // The name is a substring of the path. Only anchored wildcards need both checks.
            Self::Plain(text) => contains_ascii_case_insensitive(path, text),
            Self::Wildcard(pattern) => {
                let name = file_name_from_path(path);
                wildcard_match_ascii_insensitive(pattern, name, scratch)
                    || (name.len() != path.len()
                        && wildcard_match_ascii_insensitive(pattern, path, scratch))
            }
        }
    }
}

#[derive(Clone, Copy)]
enum QueryOp {
    And,
    Or,
}

impl SearchQuery {
    pub(crate) fn parse(query: &str) -> Self {
        let query = query.trim();
        let expr = match parse_boolean_query(query) {
            Some(groups) => SearchExpr::Or(groups),
            None => SearchExpr::Single(Term::compile(query.to_owned())),
        };
        Self {
            expr,
            scratch: Vec::new(),
        }
    }

    pub(crate) fn matches_item(&mut self, item: &SearchItem) -> bool {
        let mut matches = |term: &Term| term.matches(&item.path, &mut self.scratch);
        match &self.expr {
            SearchExpr::Single(term) => matches(term),
            SearchExpr::Or(groups) => groups.iter().any(|terms| terms.iter().all(&mut matches)),
        }
    }
}

pub(crate) fn query_has_incomplete_boolean_logic(query: &str) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return false;
    }

    let mut saw_operator = false;
    let mut expecting_term = false;
    let mut saw_term = false;

    for word in query.split_whitespace() {
        if parse_query_operator(word).is_some() {
            saw_operator = true;
            if !saw_term || expecting_term {
                return true;
            }
            expecting_term = true;
        } else {
            saw_term = true;
            expecting_term = false;
        }
    }

    saw_operator && expecting_term
}

fn parse_boolean_query(query: &str) -> Option<Vec<Vec<Term>>> {
    if query.is_empty() {
        return None;
    }

    let mut terms = Vec::new();
    let mut operators = Vec::new();
    let mut term_words = Vec::new();

    for word in query.split_whitespace() {
        if let Some(op) = parse_query_operator(word) {
            if term_words.is_empty() {
                return None;
            }
            terms.push(term_words.join(" "));
            operators.push(op);
            term_words.clear();
        } else {
            term_words.push(word);
        }
    }

    if operators.is_empty() || term_words.is_empty() {
        return None;
    }
    terms.push(term_words.join(" "));

    let mut groups: Vec<Vec<Term>> = vec![Vec::new()];
    for (idx, term) in terms.into_iter().enumerate() {
        groups.last_mut()?.push(Term::compile(term));
        if let Some(QueryOp::Or) = operators.get(idx) {
            groups.push(Vec::new());
        }
    }

    Some(groups)
}

fn parse_query_operator(word: &str) -> Option<QueryOp> {
    if word.eq_ignore_ascii_case("and") {
        Some(QueryOp::And)
    } else if word.eq_ignore_ascii_case("or") {
        Some(QueryOp::Or)
    } else {
        None
    }
}

pub(crate) fn contains_ascii_case_insensitive(haystack: &str, needle_lower_ascii: &str) -> bool {
    if needle_lower_ascii.is_empty() {
        return true;
    }

    let h = haystack.as_bytes();
    let n = needle_lower_ascii.as_bytes();
    if n.len() > h.len() {
        return false;
    }

    if n.len() == 1 {
        let b = n[0];
        return h.iter().any(|ch| ch.to_ascii_lowercase() == b);
    }

    let first = n[0];
    for start in 0..=h.len() - n.len() {
        if h[start].to_ascii_lowercase() != first {
            continue;
        }

        let mut ok = true;
        for i in 1..n.len() {
            if h[start + i].to_ascii_lowercase() != n[i] {
                ok = false;
                break;
            }
        }
        if ok {
            return true;
        }
    }

    false
}

fn wildcard_match_ascii_insensitive(p: &[char], text: &str, t: &mut Vec<char>) -> bool {
    t.clear();
    t.extend(text.chars());

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == t[ti].to_ascii_lowercase() || p[pi] == '?') {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}

pub(crate) fn truncate_middle(input: &str, max_chars: usize) -> String {
    let chars: Vec<char> = input.chars().collect();
    if chars.len() <= max_chars {
        return input.to_string();
    }

    if max_chars <= 3 {
        return "...".to_string();
    }

    let keep = max_chars - 3;
    let left = keep / 2;
    let right = keep - left;

    let start: String = chars[..left].iter().collect();
    let end: String = chars[chars.len().saturating_sub(right)..].iter().collect();
    format!("{}...{}", start, end)
}

pub(crate) fn file_type_color(name: &str) -> Color {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".rs") {
        Color::Rgb(255, 153, 85)
    } else if lower.ends_with(".ts") || lower.ends_with(".tsx") {
        Color::Rgb(99, 179, 237)
    } else if lower.ends_with(".js") || lower.ends_with(".jsx") {
        Color::Rgb(246, 224, 94)
    } else if lower.ends_with(".json") {
        Color::Rgb(104, 211, 145)
    } else if lower.ends_with(".md") {
        Color::Rgb(180, 178, 255)
    } else {
        Color::Rgb(220, 220, 220)
    }
}

pub(crate) fn file_name_from_path(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SearchItemKind;

    #[test]
    fn contains_ascii_case_insensitive_works() {
        assert!(contains_ascii_case_insensitive("HelloWorld", "hello"));
        assert!(!contains_ascii_case_insensitive("HelloWorld", "xyz"));
    }

    #[test]
    fn wildcard_match_works() {
        let item = SearchItem {
            path: "C:\\tmp\\notes.txt".into(),
            modified_unix_secs: 0,
            kind: SearchItemKind::File,
        };
        assert!(SearchQuery::parse("n*.txt").matches_item(&item));
        assert!(SearchQuery::parse("*tmp*").matches_item(&item));
        let item = SearchItem {
            path: "café.TXT".into(),
            ..item
        };
        assert!(SearchQuery::parse("caf?.txt").matches_item(&item));
        assert!(SearchQuery::parse("*?é*.txt").matches_item(&item));
        assert!(!SearchQuery::parse("caf??.txt").matches_item(&item));
    }

    #[test]
    fn compiled_wildcards_reuse_storage_across_terms_and_unicode_paths() {
        let mut query = SearchQuery::parse("n*.txt AND *tmp* OR ?.rs");
        for (path, expected) in [
            (r"C:\tmp\notes.txt", true),
            ("notes.txt", false),
            ("😀.rs", true),
            ("ab.rs", false),
            ("a.rs", true),
            (r"C:\tmp\N.txt", true),
        ] {
            let item = SearchItem {
                path: path.into(),
                modified_unix_secs: 0,
                kind: SearchItemKind::File,
            };
            assert_eq!(query.matches_item(&item), expected, "{path}");
        }
    }

    #[test]
    fn boolean_and_requires_all_terms() {
        let item = SearchItem {
            path: "C:\\tmp\\project notes.txt".into(),
            modified_unix_secs: 0,
            kind: SearchItemKind::File,
        };

        assert!(SearchQuery::parse("project AND notes").matches_item(&item));
        assert!(!SearchQuery::parse("project AND report").matches_item(&item));
    }

    #[test]
    fn boolean_or_allows_any_group() {
        let item = SearchItem {
            path: "C:\\tmp\\budget.xlsx".into(),
            modified_unix_secs: 0,
            kind: SearchItemKind::File,
        };

        assert!(SearchQuery::parse("notes OR budget").matches_item(&item));
        assert!(SearchQuery::parse("notes OR bud*").matches_item(&item));
        assert!(!SearchQuery::parse("notes OR report").matches_item(&item));
    }

    #[test]
    fn boolean_and_binds_inside_or_groups() {
        let item = SearchItem {
            path: "C:\\tmp\\client invoice.pdf".into(),
            modified_unix_secs: 0,
            kind: SearchItemKind::File,
        };

        assert!(SearchQuery::parse("notes AND draft OR client AND invoice").matches_item(&item));
        assert!(!SearchQuery::parse("notes OR client AND draft").matches_item(&item));
    }

    #[test]
    fn boolean_operators_must_be_standalone_words() {
        let item = SearchItem {
            path: "C:\\tmp\\candy orange.txt".into(),
            modified_unix_secs: 0,
            kind: SearchItemKind::File,
        };

        assert!(matches!(
            SearchQuery::parse("candy").expr,
            SearchExpr::Single(_)
        ));
        assert!(matches!(
            SearchQuery::parse("orange").expr,
            SearchExpr::Single(_)
        ));
        assert!(SearchQuery::parse("candy orange").matches_item(&item));
    }

    #[test]
    fn incomplete_boolean_queries_are_detected() {
        assert!(query_has_incomplete_boolean_logic("AND"));
        assert!(query_has_incomplete_boolean_logic("OR"));
        assert!(query_has_incomplete_boolean_logic("project AND"));
        assert!(query_has_incomplete_boolean_logic("project OR"));
        assert!(query_has_incomplete_boolean_logic("project AND OR notes"));
        assert!(!query_has_incomplete_boolean_logic("project"));
        assert!(!query_has_incomplete_boolean_logic("project AND notes"));
        assert!(!query_has_incomplete_boolean_logic("project OR notes"));
    }
}
