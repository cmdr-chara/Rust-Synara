// JavaScript \s includes the BOM and excludes the Unicode next-line character.
fn separator(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

pub(super) fn invocation(message: &str) -> Option<String> {
    if !message.contains(['/', '@']) {
        return None;
    }
    let mut parts = message
        .split(separator)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    let index = parts.iter().position(|word| {
        ["/automation", "@automation", "@automation:"]
            .iter()
            .any(|marker| word.eq_ignore_ascii_case(marker))
    })?;
    parts.remove(index);
    Some(parts.join(" "))
}

pub(super) fn references_skill(prompt: &str) -> bool {
    prompt.split(separator).any(|word| {
        let Some(token) = word.strip_prefix('$') else {
            return false;
        };
        let name = token
            .split([',', '.', '!', '?', ';', ':'])
            .next()
            .unwrap_or_default();
        name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    })
}
