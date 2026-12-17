// FILE: sign_in_output.rs
// Purpose: Port of upstream providerSignInOutput.ts — reads what a provider CLI's login
//          printed so the sign-in window can offer the login link and the code field
//          itself instead of only showing the raw terminal.

use regex::Regex;

fn control_sequence() -> &'static Regex {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]"#).unwrap()
    })
}

fn url_start() -> &'static Regex {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r#"https?://"#).unwrap())
}

fn url_characters() -> &'static Regex {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r#"^[A-Za-z0-9\-._~:/?#\[\]@!$&'()*+,;=%]+$"#).unwrap())
}

fn code_prompt() -> &'static Regex {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r#"(?i)\b(?:paste|enter)\b[^\n]{0,60}\bcode\b"#).unwrap())
}

fn trailing_punctuation() -> &'static Regex {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r#"[.,;:)\]]+$"#).unwrap())
}

pub fn strip_terminal_control(raw: &str) -> String {
    control_sequence().replace_all(raw, "").replace('\r', "")
}

/// A link starting at `start`, rejoined across hard wraps: CLIs that lay their output out
/// themselves break a long link at the terminal width, so following lines made only of
/// link characters belong to it. A blank line or a line with spaces ends it.
fn read_wrapped_url(lines: &[&str], line_index: usize, start: usize) -> String {
    let line = lines.get(line_index).copied().unwrap_or("");
    let tail = line.get(start..).unwrap_or("");
    let url = tail.split_whitespace().next().unwrap_or("").to_string();
    // Only a line the link ran to the end of can continue on the next one.
    if tail != url {
        return url;
    }
    let mut url = url;
    for next in lines.iter().skip(line_index + 1) {
        if next.is_empty() || !url_characters().is_match(next) {
            break;
        }
        url.push_str(next);
    }
    url
}

fn host_of(candidate: &str) -> Option<String> {
    let after_scheme = candidate.split_once("://")?.1;
    let authority_end = after_scheme
        .find(|c| c == '/' || c == '?' || c == '#')
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    // userinfo is not expected in sign-in links but must not confuse the host.
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        match host_port.find(']') {
            Some(end) => &host_port[..=end],
            None => host_port,
        }
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

fn is_sign_in_url(candidate: &str) -> bool {
    match host_of(candidate) {
        // A local callback server is where the browser reports back, not a page to visit.
        Some(host) => !matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]" | "0.0.0.0"),
        None => false,
    }
}

/// Returns (url, asks_for_code) exactly like upstream parseProviderSignInOutput.
pub fn parse_provider_sign_in_output(raw: &str) -> (Option<String>, bool) {
    let text = strip_terminal_control(raw);
    let lines: Vec<&str> = text.split('\n').map(|line| line.trim_end()).collect();
    let mut url: Option<String> = None;
    'outer: for (index, line) in lines.iter().enumerate() {
        for found in url_start().find_iter(line) {
            // Sentence punctuation after a link is not part of it.
            let candidate = trailing_punctuation()
                .replace(&read_wrapped_url(&lines, index, found.start()), "")
                .to_string();
            if is_sign_in_url(&candidate) {
                url = Some(candidate);
                break 'outer;
            }
        }
    }
    (url, code_prompt().is_match(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_control_sequences_and_finds_sign_in_link() {
        let raw = "[32mOpen this page to sign in[0m\nhttps://auth.example.com/device?user_code=ABCD-1234\n";
        let (url, asks) = parse_provider_sign_in_output(raw);
        assert_eq!(url.as_deref(), Some("https://auth.example.com/device?user_code=ABCD-1234"));
        assert!(!asks);
    }

    #[test]
    fn rejoins_hard_wrapped_links() {
        let raw = "https://auth.example.com/very/long/device/\npath/continued-here\nnext line";
        let (url, _) = parse_provider_sign_in_output(raw);
        assert_eq!(
            url.as_deref(),
            Some("https://auth.example.com/very/long/device/path/continued-here")
        );
    }

    #[test]
    fn local_callback_hosts_are_not_sign_in_pages() {
        let raw = "listening on http://127.0.0.1:8080/callback\nopen https://claude.ai/login instead";
        let (url, _) = parse_provider_sign_in_output(raw);
        assert_eq!(url.as_deref(), Some("https://claude.ai/login"));
    }

    #[test]
    fn sentence_punctuation_is_not_part_of_the_link() {
        let raw = "visit https://example.com/auth, then return.";
        let (url, _) = parse_provider_sign_in_output(raw);
        assert_eq!(url.as_deref(), Some("https://example.com/auth"));
    }

    #[test]
    fn code_prompt_detection_matches_upstream_wording() {
        let (_, asks) = parse_provider_sign_in_output("Paste the code shown in your browser:");
        assert!(asks);
        let (_, asks) = parse_provider_sign_in_output("enter authorization code:");
        assert!(asks);
        let (_, asks) = parse_provider_sign_in_output("waiting for browser");
        assert!(!asks);
    }

    #[test]
    fn no_url_when_absent() {
        let (url, _) = parse_provider_sign_in_output("plain output\nno links here");
        assert_eq!(url, None);
    }

    #[test]
    fn ipv6_callback_host_is_not_a_sign_in_page() {
        assert!(!is_sign_in_url("http://[::1]:9000/cb"));
        assert!(is_sign_in_url("https://example.com/x"));
    }
}
