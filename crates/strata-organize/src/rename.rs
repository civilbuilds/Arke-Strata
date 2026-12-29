//! Template expansion and Windows file name validation for organizer output.

use std::fmt::Write as _;

pub(crate) fn expand_template(
    template: &str,
    mut value: impl FnMut(&str) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '{' {
            let mut token = String::new();
            let mut closed = false;
            for next in chars.by_ref() {
                if next == '}' {
                    closed = true;
                    break;
                }
                token.push(next);
            }
            if closed {
                if let Some(replacement) = value(&token) {
                    out.push_str(&replacement);
                } else {
                    let _ = write!(out, "{{{token}}}");
                }
            } else {
                out.push('{');
                out.push_str(&token);
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub(crate) fn validate(name: &str) -> Result<(), ()> {
    if name.trim().is_empty()
        || name.ends_with(['.', ' '])
        || name.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
        || name.chars().any(char::is_control)
    {
        return Err(());
    }
    if name.encode_utf16().count() > 255 {
        return Err(());
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
    {
        return Err(());
    }
    Ok(())
}
