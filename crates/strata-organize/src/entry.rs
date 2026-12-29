//! Name matching helpers used by the ported rule model.

pub(crate) fn fold_case(s: &str) -> String {
    use unicode_normalization::{IsNormalized, UnicodeNormalization as _, is_nfc_quick};
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let composed: std::borrow::Cow<str> = if is_nfc_quick(s.chars()) == IsNormalized::Yes {
        s.into()
    } else {
        s.nfc().collect::<String>().into()
    };
    composed
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|&c| {
            c != '\u{307}'
                && c != '\u{0640}'
                && !('\u{064B}'..='\u{065F}').contains(&c)
                && c != '\u{0670}'
        })
        .map(|c| match c {
            'ı' => 'i',
            '\u{0671}' => 'ا',
            _ => c,
        })
        .collect()
}

pub(crate) fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    fold_case(haystack).contains(&fold_case(needle))
}

pub(crate) fn matches_patterns(spec: &str, name: &str) -> bool {
    let name: Vec<char> = fold_case(name).chars().collect();
    spec.split(';')
        .map(|p| fold_case(p.trim()))
        .filter(|p| !p.is_empty())
        .any(|p| p == "*" || p == "*.*" || glob(&p.chars().collect::<Vec<_>>(), &name))
}

fn glob(pattern: &[char], name: &[char]) -> bool {
    let (mut p, mut n, mut star, mut mark) = (0, 0, None, 0);
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            mark = n;
            p += 1;
        } else if let Some(s) = star {
            p = s + 1;
            mark += 1;
            n = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}
