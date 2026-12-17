//! Sensitive argument redaction for process-table diagnostics, mirroring
//! upstream `processArgumentRedaction.ts`. Sensitive environment names and
//! flag values are replaced fail-closed before public process text is emitted.

use regex::Regex;
use std::sync::LazyLock;

const REDACTED: &str = "[redacted]";
const MAX_SHELL_ASSIGNMENT_SCAN_CHARS: usize = 16_384;
const MAX_SHELL_EXPANSION_DEPTH: usize = 128;

pub(crate) const MAX_PROCESS_ARGS_CHARS: usize = 1_000;

pub(crate) struct RedactSensitiveProcessArgsOptions {
    pub(crate) truncate_sensitive_environment_remainder: bool,
}

impl Default for RedactSensitiveProcessArgsOptions {
    fn default() -> Self {
        Self {
            truncate_sensitive_environment_remainder: false,
        }
    }
}

static ENV_ASSIGNMENT_START_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(^|[\s;&|()'"])((?:--?(?:e|env|environment|set-?env)=)?)([A-Za-z_][A-Za-z0-9_]*)(?:\+)?="#,
    )
    .expect("environment assignment pattern")
});

static SENSITIVE_ENV_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:API_?KEY|ACCESS_TOKEN|AUTH|AUTH_TOKEN|AUTHORIZATION|CREDENTIALS?|KEY|MYSQL_PWD|PASS|PASSWORD|PASSPHRASE|PGPASSWORD|REDISCLI_AUTH|SECRET|TOKEN)$",
    )
    .expect("sensitive environment name pattern")
});

static SENSITIVE_ENV_NAME_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"_(?:API_?KEY|ACCESS_TOKEN|AUTH|AUTH_TOKEN|AUTHORIZATION|CREDENTIALS?|KEY|PASS|PASSWORD|PASSPHRASE|SECRET|TOKEN)$",
    )
    .expect("sensitive environment suffix pattern")
});

static SENSITIVE_FLAG_VALUE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(--?(?:api[-_]?key|auth|authorization|key|password|secret|token)(?:=|\s+))(?:(?:"(?:\\.|[^"\\])*(?:"|$)|'(?:\\.|[^'\\])*(?:'|$)|`(?:\\.|[^`\\])*(?:`|$)|[^\s'"`]+)+)"#,
    )
    .expect("sensitive flag value pattern")
});

static URL_CREDENTIALS_AT_VALUE_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^["']?[a-z][a-z0-9+.-]*://[^/?#\s]+@"#)
        .expect("credentialed URL-at-value pattern")
});

static URL_CREDENTIALS_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://)[^/?#\s]+@")
        .expect("credentialed URL pattern")
});

static BEARER_TOKEN_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(Bearer\s+)[A-Za-z0-9._~+/=-]+").expect("bearer token pattern")
});

static SECRET_KEY_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bsk-[A-Za-z0-9_-]{8,}\b").expect("secret key pattern"));

static SYNARA_SECRET_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bsyn_(?:pair|mcp)_v1_[A-Za-z0-9_-]+\b").expect("synara secret pattern")
});

fn is_regex_whitespace(character: char) -> bool {
    character.is_whitespace() || character == '\u{feff}'
}

fn is_sensitive_environment_name(name: Option<&str>) -> bool {
    let Some(name) = name else {
        return false;
    };
    if name.is_empty() {
        return false;
    }
    let normalized = name.to_uppercase();
    SENSITIVE_ENV_NAME.is_match(&normalized) || SENSITIVE_ENV_NAME_SUFFIX.is_match(&normalized)
}

fn redact_sensitive_environment_remainder(args: &str) -> String {
    for captures in ENV_ASSIGNMENT_START_PATTERN.captures_iter(args) {
        let whole = captures.get(0).expect("whole environment match");
        let name = captures.get(3).map(|m| m.as_str());
        let value_start = whole.end();
        if !is_sensitive_environment_name(name)
            && !URL_CREDENTIALS_AT_VALUE_START.is_match(&args[value_start..])
        {
            continue;
        }
        let mut result = String::with_capacity(value_start + REDACTED.len());
        result.push_str(&args[..value_start]);
        result.push_str(REDACTED);
        return result;
    }
    args.to_string()
}

fn starts_with_chars(chars: &[char], index: usize, needle: &str) -> bool {
    let mut cursor = index;
    for expected in needle.chars() {
        if chars.get(cursor).copied() != Some(expected) {
            return false;
        }
        cursor += 1;
    }
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpansionKind {
    Arithmetic,
    Command,
    Group,
    LegacyArithmetic,
    Parameter,
}

#[derive(Clone, Copy)]
struct ExpansionSpec {
    close: &'static str,
    kind: ExpansionKind,
    length: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CasePhase {
    Patterns,
    Subject,
}

struct ShellCaseState {
    phase: CasePhase,
    subject_seen: bool,
    expect_pattern: bool,
}

struct ShellExpansion {
    close: &'static str,
    kind: ExpansionKind,
    quote: Option<char>,
    command_position: bool,
    cases: Vec<ShellCaseState>,
    active_command: Option<usize>,
    active_nongroup: Option<usize>,
}

fn expansion_at_cursor(chars: &[char], index: usize) -> Option<ExpansionSpec> {
    if starts_with_chars(chars, index, "$((") {
        return Some(ExpansionSpec {
            close: "))",
            kind: ExpansionKind::Arithmetic,
            length: 3,
        });
    }
    if starts_with_chars(chars, index, "$(") {
        return Some(ExpansionSpec {
            close: ")",
            kind: ExpansionKind::Command,
            length: 2,
        });
    }
    if starts_with_chars(chars, index, "${") {
        return Some(ExpansionSpec {
            close: "}",
            kind: ExpansionKind::Parameter,
            length: 2,
        });
    }
    if starts_with_chars(chars, index, "$[") {
        return Some(ExpansionSpec {
            close: "]",
            kind: ExpansionKind::LegacyArithmetic,
            length: 2,
        });
    }
    None
}

fn push_expansion(expansions: &mut Vec<ShellExpansion>, spec: ExpansionSpec) {
    let parent = expansions
        .last()
        .map(|entry| (entry.active_command, entry.active_nongroup));
    let current_index = expansions.len();
    let mut entry = ShellExpansion {
        close: spec.close,
        kind: spec.kind,
        quote: None,
        command_position: spec.kind == ExpansionKind::Command,
        cases: Vec::new(),
        active_command: parent.and_then(|(active, _)| active),
        active_nongroup: parent.and_then(|(_, nongroup)| nongroup),
    };
    if entry.kind == ExpansionKind::Command {
        entry.active_command = Some(current_index);
    }
    if entry.kind != ExpansionKind::Group {
        entry.active_nongroup = Some(current_index);
    }
    expansions.push(entry);
}

fn active_command_expansion(expansions: &[ShellExpansion]) -> Option<usize> {
    expansions.last().and_then(|entry| entry.active_command)
}

fn bounded_shell_assignment_value_end(
    chars: &[char],
    value_start: usize,
    boundary: Option<char>,
) -> usize {
    const COMMAND_LIST_PREFIX_WORDS: &[&str] = &[
        "do", "elif", "else", "if", "then", "time", "until", "while",
    ];

    let outer_boundary_quote = match boundary {
        Some(quote) if quote == '\'' || quote == '"' => Some(quote),
        _ => None,
    };
    let mut word_quote = outer_boundary_quote;
    let mut expansions: Vec<ShellExpansion> = Vec::new();
    let mut index = value_start;

    while index < chars.len() {
        if index - value_start >= MAX_SHELL_ASSIGNMENT_SCAN_CHARS
            || expansions.len() > MAX_SHELL_EXPANSION_DEPTH
        {
            return chars.len();
        }
        let character = chars[index];

        if character == '\\' {
            if chars.get(index + 1) != Some(&'\n') {
                if let Some(command_index) = active_command_expansion(&expansions) {
                    if let Some(case_state) = expansions[command_index].cases.last_mut() {
                        if case_state.phase == CasePhase::Subject {
                            case_state.subject_seen = true;
                        }
                    }
                    expansions[command_index].command_position = false;
                }
            }
            index += 2;
            continue;
        }

        if !expansions.is_empty() {
            let top = expansions.len() - 1;

            if let Some(active_quote) = expansions[top].quote {
                if character == active_quote {
                    expansions[top].quote = None;
                    index += 1;
                    continue;
                }
                let nested = if active_quote != '\'' {
                    expansion_at_cursor(chars, index)
                } else {
                    None
                };
                if let Some(spec) = nested {
                    if spec.kind == ExpansionKind::Command {
                        return chars.len();
                    }
                    push_expansion(&mut expansions, spec);
                    index += spec.length;
                    continue;
                }
                index += 1;
                continue;
            }

            if character == '\'' || character == '"' || character == '`' {
                if let Some(command_index) = active_command_expansion(&expansions) {
                    if let Some(case_state) = expansions[command_index].cases.last_mut() {
                        if case_state.phase == CasePhase::Subject {
                            case_state.subject_seen = true;
                        }
                    }
                    expansions[command_index].command_position = false;
                }
                expansions[top].quote = Some(character);
                index += 1;
                continue;
            }

            if active_command_expansion(&expansions).is_some()
                && starts_with_chars(chars, index, "<<")
            {
                return chars.len();
            }

            let active_case = if expansions[top].kind == ExpansionKind::Command {
                expansions[top]
                    .cases
                    .last()
                    .map(|case_state| (case_state.phase, case_state.expect_pattern))
            } else {
                None
            };

            if let Some((CasePhase::Patterns, false)) = active_case {
                if starts_with_chars(chars, index, ";;&")
                    || starts_with_chars(chars, index, ";;")
                    || starts_with_chars(chars, index, ";&")
                {
                    if let Some(case_state) = expansions[top].cases.last_mut() {
                        case_state.expect_pattern = true;
                    }
                    expansions[top].command_position = true;
                    index += if starts_with_chars(chars, index, ";;&") {
                        3
                    } else {
                        2
                    };
                    continue;
                }
            }

            let close = expansions[top].close;
            if starts_with_chars(chars, index, close) {
                let close_length = close.chars().count();
                let expect_pattern = active_case.is_some_and(|(_, expect)| expect);
                if expansions[top].kind == ExpansionKind::Command && expect_pattern {
                    if let Some(case_state) = expansions[top].cases.last_mut() {
                        case_state.expect_pattern = false;
                    }
                    expansions[top].command_position = true;
                    index += 1;
                    continue;
                }
                expansions.pop();
                index += close_length;
                continue;
            }

            if let Some(spec) = expansion_at_cursor(chars, index) {
                if spec.kind == ExpansionKind::Command {
                    return chars.len();
                }
                if let Some(command_index) = active_command_expansion(&expansions) {
                    if let Some(case_state) = expansions[command_index].cases.last_mut() {
                        if case_state.phase == CasePhase::Subject {
                            case_state.subject_seen = true;
                        }
                    }
                    expansions[command_index].command_position = false;
                }
                push_expansion(&mut expansions, spec);
                index += spec.length;
                continue;
            }

            if let Some(command_index) = active_command_expansion(&expansions) {
                if character == '#'
                    && (index == value_start
                        || chars.get(index - 1).is_some_and(|previous| {
                            is_regex_whitespace(*previous)
                                || matches!(*previous, ';' | '&' | '|' | '(' | ')')
                        }))
                {
                    while index < chars.len() && chars[index] != '\n' {
                        index += 1;
                    }
                    expansions[command_index].command_position = true;
                    continue;
                }
            }

            let shell_expansion_kind = expansions[top]
                .active_nongroup
                .map(|entry_index| expansions[entry_index].kind);
            let groups_bracket = character == '['
                && matches!(
                    shell_expansion_kind,
                    Some(ExpansionKind::Arithmetic | ExpansionKind::LegacyArithmetic)
                );
            if character == '(' || character == '{' || groups_bracket {
                let close = if character == '(' {
                    ")"
                } else if character == '{' {
                    "}"
                } else {
                    "]"
                };
                push_expansion(
                    &mut expansions,
                    ExpansionSpec {
                        close,
                        kind: ExpansionKind::Group,
                        length: 1,
                    },
                );
                index += 1;
                continue;
            }

            if let Some(command_index) = active_command_expansion(&expansions) {
                let marks_subject = expansions[command_index]
                    .cases
                    .last()
                    .is_some_and(|case_state| {
                        case_state.phase == CasePhase::Subject
                            && !(is_regex_whitespace(character)
                                || character.is_ascii_alphabetic()
                                || character == '_')
                    });
                if marks_subject {
                    if let Some(case_state) = expansions[command_index].cases.last_mut() {
                        case_state.subject_seen = true;
                    }
                    expansions[command_index].command_position = false;
                }
            }

            if character.is_ascii_alphabetic() || character == '_' {
                let mut word_end = index + 1;
                while word_end < chars.len()
                    && (chars[word_end].is_ascii_alphanumeric() || chars[word_end] == '_')
                {
                    word_end += 1;
                }
                if let Some(command_index) = active_command_expansion(&expansions) {
                    let word: String = chars[index..word_end].iter().collect();
                    let last_case = expansions[command_index].cases.last().map(|case_state| {
                        (
                            case_state.phase,
                            case_state.subject_seen,
                            case_state.expect_pattern,
                        )
                    });
                    let command_position = expansions[command_index].command_position;
                    if matches!(
                        last_case,
                        Some((CasePhase::Subject, _, _))
                    ) {
                        let subject_seen = matches!(
                            last_case,
                            Some((CasePhase::Subject, true, _))
                        );
                        if word == "in" && subject_seen {
                            if let Some(case_state) = expansions[command_index].cases.last_mut() {
                                case_state.phase = CasePhase::Patterns;
                                case_state.expect_pattern = true;
                            }
                            expansions[command_index].command_position = true;
                        } else {
                            if let Some(case_state) = expansions[command_index].cases.last_mut() {
                                case_state.subject_seen = true;
                            }
                            expansions[command_index].command_position = false;
                        }
                    } else if matches!(
                        last_case,
                        Some((CasePhase::Patterns, _, true))
                    ) && command_position
                        && word == "esac"
                    {
                        expansions[command_index].cases.pop();
                        expansions[command_index].command_position = false;
                    } else if command_position
                        && word == "case"
                        && !matches!(
                            last_case,
                            Some((CasePhase::Patterns, _, true))
                        )
                    {
                        expansions[command_index].cases.push(ShellCaseState {
                            phase: CasePhase::Subject,
                            subject_seen: false,
                            expect_pattern: false,
                        });
                        expansions[command_index].command_position = false;
                    } else if command_position
                        && COMMAND_LIST_PREFIX_WORDS.contains(&word.as_str())
                    {
                        expansions[command_index].command_position = true;
                    } else {
                        expansions[command_index].command_position = false;
                    }
                }
                index = word_end;
                continue;
            }

            if character == ';' || character == '&' || character == '|' || character == '\n' {
                if let Some(command_index) = active_command_expansion(&expansions) {
                    expansions[command_index].command_position = true;
                }
            }
            index += 1;
            continue;
        }

        if let Some(active_word_quote) = word_quote {
            if character == active_word_quote {
                if Some(active_word_quote) == outer_boundary_quote {
                    let next = chars.get(index + 1).copied();
                    return if next.is_none()
                        || next.is_some_and(|c| {
                            is_regex_whitespace(c) || matches!(c, ';' | '&' | '|' | ')')
                        })
                    {
                        index
                    } else {
                        chars.len()
                    };
                }
                word_quote = None;
                index += 1;
                continue;
            }
            let nested = if active_word_quote != '\'' {
                expansion_at_cursor(chars, index)
            } else {
                None
            };
            if let Some(spec) = nested {
                if spec.kind == ExpansionKind::Command {
                    return chars.len();
                }
                push_expansion(&mut expansions, spec);
                index += spec.length;
                continue;
            }
            index += 1;
            continue;
        }

        if character == '\'' || character == '"' || character == '`' {
            word_quote = Some(character);
            index += 1;
            continue;
        }

        if let Some(spec) = expansion_at_cursor(chars, index) {
            if spec.kind == ExpansionKind::Command {
                return chars.len();
            }
            push_expansion(&mut expansions, spec);
            index += spec.length;
            continue;
        }

        if starts_with_chars(chars, index, "<(") || starts_with_chars(chars, index, ">(") {
            return chars.len();
        }
        if character == '(' {
            return chars.len();
        }
        if is_regex_whitespace(character)
            || matches!(character, ';' | '&' | '|' | '(' | ')' | '<' | '>')
        {
            break;
        }
        index += 1;
    }

    index
}

fn redact_bounded_sensitive_environment_values(args: &str) -> String {
    let chars: Vec<char> = args.chars().collect();
    let char_offsets: Vec<usize> = args
        .char_indices()
        .map(|(offset, _)| offset)
        .chain(std::iter::once(args.len()))
        .collect();
    let mut result = String::new();
    let mut cursor = 0usize;

    for captures in ENV_ASSIGNMENT_START_PATTERN.captures_iter(args) {
        let Some(name) = captures.get(3).map(|m| m.as_str()) else {
            continue;
        };
        if !is_sensitive_environment_name(Some(name)) {
            continue;
        }
        let whole = captures.get(0).expect("whole environment match");
        let boundary = captures
            .get(1)
            .and_then(|m| m.as_str().chars().next());
        let value_start = whole.end();
        if value_start < cursor {
            continue;
        }
        let value_start_char = args[..value_start].chars().count();
        let value_end_char = bounded_shell_assignment_value_end(&chars, value_start_char, boundary);
        let value_end = char_offsets[value_end_char];
        result.push_str(&args[cursor..value_start]);
        result.push_str(REDACTED);
        cursor = value_end;
    }
    result.push_str(&args[cursor..]);
    result
}

pub(crate) fn redact_sensitive_process_args(args: &str) -> String {
    redact_sensitive_process_args_with_options(
        args,
        &RedactSensitiveProcessArgsOptions::default(),
    )
}

pub(crate) fn redact_sensitive_process_args_with_options(
    args: &str,
    options: &RedactSensitiveProcessArgsOptions,
) -> String {
    let environment_redacted = if options.truncate_sensitive_environment_remainder {
        redact_sensitive_environment_remainder(args)
    } else {
        redact_bounded_sensitive_environment_values(args)
    };

    let mut result = SENSITIVE_FLAG_VALUE_PATTERN
        .replace_all(&environment_redacted, "${1}[redacted]")
        .into_owned();
    result = URL_CREDENTIALS_PATTERN
        .replace_all(&result, "${1}[redacted]@")
        .into_owned();
    result = BEARER_TOKEN_PATTERN
        .replace_all(&result, "${1}[redacted]")
        .into_owned();
    result = SECRET_KEY_PATTERN.replace_all(&result, REDACTED).into_owned();
    result = SYNARA_SECRET_PATTERN
        .replace_all(&result, REDACTED)
        .into_owned();
    result
}

pub(crate) fn redact_process_table_args(args: &str) -> String {
    let redacted = redact_sensitive_process_args_with_options(
        args,
        &RedactSensitiveProcessArgsOptions {
            truncate_sensitive_environment_remainder: true,
        },
    );
    // Upstream slices JavaScript strings by UTF-16 code unit. Rust strings
    // cannot represent a trailing lone surrogate, so stop at the last whole
    // scalar inside the same budget.
    let mut units = 0usize;
    for (index, character) in redacted.char_indices() {
        let next = units + character.len_utf16();
        if next > MAX_PROCESS_ARGS_CHARS {
            return redacted[..index].to_string();
        }
        units = next;
    }
    redacted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redact_process_table(args: &str) -> String {
        redact_sensitive_process_args_with_options(
            args,
            &RedactSensitiveProcessArgsOptions {
                truncate_sensitive_environment_remainder: true,
            },
        )
    }

    #[test]
    fn redacts_complete_sensitive_flag_values_variants() {
        for (args, expected) in [
            (
                "tool --api-key secret --token=other --verbose",
                "tool --api-key [redacted] --token=[redacted] --verbose",
            ),
            (
                r#"tool --password "correct horse" --token='alpha beta' --verbose"#,
                "tool --password [redacted] --token=[redacted] --verbose",
            ),
            (
                r#"tool --password=prefix"correct horse"suffix --token='alpha'" beta" --verbose"#,
                "tool --password=[redacted] --token=[redacted] --verbose",
            ),
            (
                "tool --secret=`gamma delta`suffix --verbose",
                "tool --secret=[redacted] --verbose",
            ),
            (
                r#"tool --password "correct horse"#,
                "tool --password [redacted]",
            ),
        ] {
            assert_eq!(redact_sensitive_process_args(args), expected, "{args}");
        }
    }

    #[test]
    fn redacts_bearer_and_openai_style_tokens() {
        assert_eq!(
            redact_sensitive_process_args("Bearer abc.def sk-abcdefgh1234 keep-me"),
            "Bearer [redacted] [redacted] keep-me"
        );
    }

    #[test]
    fn redacts_synara_pairing_and_mcp_credentials() {
        assert_eq!(
            redact_sensitive_process_args(
                "synara mcp pair --code syn_pair_v1_short-lived syn_mcp_v1_client-secret"
            ),
            "synara mcp pair --code [redacted] [redacted]"
        );
    }

    #[test]
    fn redacts_common_secret_environment_names_in_process_table_output() {
        for name in [
            "AWS_SECRET_ACCESS_KEY",
            "PRIVATE_KEY",
            "SECRET_KEY",
            "AWS_SESSION_TOKEN",
            "JWT_SIGNING_KEY",
            "ENCRYPTION_KEY",
            "MASTER_KEY",
            "AUTH",
            "CREDENTIAL",
            "DB_PASS",
            "PASSWORD",
            "TOKEN",
        ] {
            assert_eq!(
                redact_process_table(&format!("env {name}=secret bun run dev")),
                format!("env {name}=[redacted]"),
                "{name}"
            );
        }
    }

    #[test]
    fn redacts_complete_shell_composed_assignment_values() {
        for assignment in [
            r#"PASSWORD="correct horse"battery"#,
            r"DB_PASSWORD=correct\ horse\ battery",
            "TOKEN=prefix'middle'suffix",
            "DB_PASSWORD=$(printf supersecret)",
            "DB_PASSWORD=`printf supersecret`",
        ] {
            let name = assignment
                .split('=')
                .next()
                .expect("assignment has name");
            assert_eq!(
                redact_process_table(&format!("env {assignment} bun run dev")),
                format!("env {name}=[redacted]"),
                "{assignment}"
            );
        }
    }

    #[test]
    fn fails_closed_when_spaced_secret_boundary_is_lost_in_process_table() {
        assert_eq!(
            redact_process_table("docker run -e APP_PASSWORD=correct horse image --verbose"),
            "docker run -e APP_PASSWORD=[redacted]"
        );
    }

    #[test]
    fn recognizes_sensitive_assignments_after_flattened_separators() {
        for separator in [";", "&&", "||", "("] {
            assert_eq!(
                redact_process_table(&format!(
                    "/bin/sh -c echo ready{separator}PASSWORD=secret app"
                )),
                format!("/bin/sh -c echo ready{separator}PASSWORD=[redacted]"),
                "{separator}"
            );
        }
    }

    #[test]
    fn recognizes_sensitive_assignments_quoted_as_complete_shell_words() {
        for quote in ["'", "\""] {
            assert_eq!(
                redact_process_table(&format!("sh -c env {quote}PASSWORD=secret{quote} sleep 30")),
                format!("sh -c env {quote}PASSWORD=[redacted]"),
                "{quote}"
            );
        }
    }

    #[test]
    fn redacts_externally_quoted_and_nested_bounded_assignment_values() {
        assert_eq!(
            redact_sensitive_process_args("'PASSWORD=correct horse' remains useful"),
            "'PASSWORD=[redacted]' remains useful"
        );
        for args in [
            "PASSWORD=$(printf x \"$(printf y)\")supersecret remains useful",
            "PASSWORD=$(case x in x) printf supersecret;; esac)suffix remains useful",
            "PASSWORD=$(case y in x) printf esac;; y) printf supersecret;; esac)suffix remains useful",
            "PASSWORD=$(case case in case) printf supersecret;; esac)suffix remains useful",
            "PASSWORD=$(case 1 in 1) printf supersecret;; esac)suffix remains useful",
            "PASSWORD=$(case \\x in x) printf supersecret;; esac)suffix remains useful",
            "PASSWORD=$(case y in x) printf noop;; # esac\ny) printf supersecret;; esac)suffix remains useful",
            "PASSWORD=$(printf noop\ncase y in y) printf supersecret;; esac\n)suffix remains useful",
            "PASSWORD=$(if true; then case y in y) printf supersecret;; esac; fi)suffix remains useful",
            "PASSWORD=$(time case y in y) printf supersecret;; esac)suffix remains useful",
            "PASSWORD=$(case y in\nx) cat <<EOF\n;;\nesac\nEOF\n;;\ny) printf supersecret;;\nesac\n)suffix remains useful",
            "PASSWORD=$(printf case)supersecret remains useful",
            "PASSWORD=$(printf [)supersecret remains useful",
            "PASSWORD=$(</dev/null case x in x) printf supersecret;; esac)suffix remains useful",
        ] {
            assert_eq!(
                redact_sensitive_process_args(args),
                "PASSWORD=[redacted]",
                "{args}"
            );
        }
        for (args, expected) in [
            (
                "PASSWORD=${UNSET:-correct horse}suffix remains useful",
                "PASSWORD=[redacted] remains useful",
            ),
            (
                "PASSWORD=$((1 + (2 * 3)))supersecret remains useful",
                "PASSWORD=[redacted] remains useful",
            ),
            (
                "PASSWORD=$[1 + 2]supersecret remains useful",
                "PASSWORD=[redacted] remains useful",
            ),
            (
                "\"PASSWORD=$(printf x \"$(printf y)\")supersecret\" remains useful",
                "\"PASSWORD=[redacted]",
            ),
        ] {
            assert_eq!(redact_sensitive_process_args(args), expected, "{args}");
        }
    }

    #[test]
    fn fails_closed_for_adjacent_segments_after_externally_quoted_assignment() {
        assert_eq!(
            redact_sensitive_process_args("env 'PASSWORD=prefix'\"correct horse\" app --verbose"),
            "env 'PASSWORD=[redacted]"
        );
    }

    #[test]
    fn fails_closed_once_nested_assignment_syntax_exceeds_scan_bound() {
        let nested = format!("{}secret{}", "(".repeat(512), ")".repeat(512));
        assert_eq!(
            redact_sensitive_process_args(&format!("PASSWORD=$({nested}) remains useful")),
            "PASSWORD=[redacted]"
        );
    }

    #[test]
    fn fails_closed_for_process_substitution_in_sensitive_assignment() {
        assert_eq!(
            redact_sensitive_process_args("PASSWORD=<(printf supersecret) remains useful"),
            "PASSWORD=[redacted]"
        );
        assert_eq!(
            redact_sensitive_process_args("PASSWORD=>(cat supersecret) remains useful"),
            "PASSWORD=[redacted]"
        );
        assert_eq!(
            redact_sensitive_process_args("'PASSWORD=prefix'<(printf supersecret) remains useful"),
            "'PASSWORD=[redacted]"
        );
        assert_eq!(
            redact_sensitive_process_args("PASSWORD=(correct horse) remains useful"),
            "PASSWORD=[redacted]"
        );
    }

    #[test]
    fn recognizes_append_style_sensitive_assignments() {
        assert_eq!(
            redact_sensitive_process_args("PASSWORD+=supersecret remains useful"),
            "PASSWORD+=[redacted] remains useful"
        );
        assert_eq!(
            redact_process_table("bash -c PASSWORD+=supersecret; sleep 30"),
            "bash -c PASSWORD+=[redacted]"
        );
    }

    #[test]
    fn recognizes_sensitive_assignments_nested_in_explicit_environment_options() {
        assert_eq!(
            redact_sensitive_process_args("systemd-run --setenv=PASSWORD=supersecret sleep infinity"),
            "systemd-run --setenv=PASSWORD=[redacted] sleep infinity"
        );
        assert_eq!(
            redact_process_table("systemd-run --setenv=PASSWORD=supersecret sleep infinity"),
            "systemd-run --setenv=PASSWORD=[redacted]"
        );
        assert_eq!(
            redact_sensitive_process_args(
                r#"systemd-run "--setenv=PASSWORD=supersecret" sleep infinity"#
            ),
            r#"systemd-run "--setenv=PASSWORD=[redacted]" sleep infinity"#
        );
        assert_eq!(
            redact_sensitive_process_args("prefix--setenv=PASSWORD=ordinary remains useful"),
            "prefix--setenv=PASSWORD=ordinary remains useful"
        );
    }

    #[test]
    fn redacts_established_database_credential_environment_names() {
        for name in ["PGPASSWORD", "MYSQL_PWD", "REDISCLI_AUTH"] {
            assert_eq!(
                redact_process_table(&format!("env {name}=supersecret server")),
                format!("env {name}=[redacted]"),
                "{name}"
            );
            assert_eq!(
                redact_sensitive_process_args(&format!("{name}=supersecret remains useful")),
                format!("{name}=[redacted] remains useful"),
                "{name}"
            );
        }
    }

    #[test]
    fn redacts_credential_bearing_environment_urls_in_process_tables() {
        assert_eq!(
            redact_process_table(
                "env DATABASE_URL=postgres://alice:supersecret@db.example/app bun run dev"
            ),
            "env DATABASE_URL=[redacted]"
        );
    }

    #[test]
    fn redacts_through_last_userinfo_marker_in_credential_urls() {
        assert_eq!(
            redact_sensitive_process_args(
                "connection postgres://alice:p@ss@db.example/app failed without retry"
            ),
            "connection postgres://[redacted]@db.example/app failed without retry"
        );
    }

    #[test]
    fn does_not_confuse_query_or_fragment_emails_with_url_credentials() {
        for url in [
            "https://example.com?email=alice@example.com",
            "https://example.com#alice@example.com",
        ] {
            assert_eq!(
                redact_sensitive_process_args(&format!("open {url} now")),
                format!("open {url} now"),
                "{url}"
            );
        }
    }

    #[test]
    fn preserves_generic_diagnostic_context_after_bounded_assignment_value() {
        assert_eq!(
            redact_sensitive_process_args("Configuration KEY=value is invalid at line 42"),
            "Configuration KEY=[redacted] is invalid at line 42"
        );
    }

    #[test]
    fn leaves_unrelated_environment_assignments_untouched() {
        let args = "env MONKEY=value TURKEY=istanbul NODE_ENV=development bun run dev";
        assert_eq!(redact_sensitive_process_args(args), args);
    }

    #[test]
    fn process_table_redaction_caps_output_length() {
        let long_args = format!("bash -c {}", "x".repeat(MAX_PROCESS_ARGS_CHARS + 50));
        let redacted = redact_process_table_args(&long_args);
        assert_eq!(redacted.chars().count(), MAX_PROCESS_ARGS_CHARS);

        let unicode_args = format!("{}😀{}", "x".repeat(MAX_PROCESS_ARGS_CHARS - 1), "y".repeat(20));
        let redacted = redact_process_table_args(&unicode_args);
        assert_eq!(redacted.encode_utf16().count(), MAX_PROCESS_ARGS_CHARS - 1);
        assert!(!redacted.contains('😀'));
    }
}
