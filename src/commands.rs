use crate::SearchScope;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Command {
    TestProgress,
    Exit,
    Elevate,
    Latest(Option<i64>),
    ToggleTracking,
    ToggleFullscreen,
    ToggleFullHeight,
    Rows(Option<usize>),
    Gpu,
    Soft,
    About,
    Reindex,
    Scope(SearchScope),
}

impl Command {
    // When multiple directives are present, dispatch only the highest priority.
    fn priority(&self) -> u8 {
        match self {
            Self::TestProgress => 0,
            Self::Exit => 1,
            Self::Elevate => 2,
            Self::Latest(_) => 3,
            Self::ToggleTracking => 4,
            Self::ToggleFullscreen => 5,
            Self::ToggleFullHeight => 6,
            Self::Rows(_) => 7,
            Self::Gpu => 8,
            Self::Soft => 9,
            Self::About => 10,
            Self::Reindex => 11,
            Self::Scope(_) => 12,
        }
    }

    fn visible(&self, tracking_enabled: bool) -> bool {
        tracking_enabled || !matches!(self, Self::Latest(_))
    }
}

pub(crate) struct CommandMenuItem {
    pub(crate) command: &'static str,
    pub(crate) description: &'static str,
    action: Command,
}

const fn item(
    command: &'static str,
    description: &'static str,
    action: Command,
) -> CommandMenuItem {
    CommandMenuItem {
        command,
        description,
        action,
    }
}

static COMMANDS: &[CommandMenuItem] = &[
    item(
        "/entire",
        "Search entire current drive",
        Command::Scope(SearchScope::EntireCurrentDrive),
    ),
    item(
        "/all",
        "Search all local drives",
        Command::Scope(SearchScope::AllLocalDrives),
    ),
    item(
        "/x:",
        "Search specific drive (example /d:)",
        Command::Scope(SearchScope::Drive('X')),
    ),
    item(
        "/testProgress",
        "Visual progress bar test",
        Command::TestProgress,
    ),
    item("/up", "Relaunch app elevated", Command::Elevate),
    item(
        "/track",
        "Toggle live event tracking",
        Command::ToggleTracking,
    ),
    item(
        "/fullscreen",
        "Toggle fullscreen window",
        Command::ToggleFullscreen,
    ),
    item(
        "/fullheight",
        "Toggle full-height mode",
        Command::ToggleFullHeight,
    ),
    item(
        "/rows",
        "Set visible result rows (example /rows 40)",
        Command::Rows(None),
    ),
    item("/gpu", "Switch to GPU renderer", Command::Gpu),
    item("/soft", "Switch to soft renderer", Command::Soft),
    item("/about", "Show app information", Command::About),
    item(
        "/latest",
        "Recent changes (/latest 30sec)",
        Command::Latest(None),
    ),
    item("/last", "Alias for /latest", Command::Latest(None)),
    item("/reindex", "Reindex current scope now", Command::Reindex),
    item("/exit", "Exit app immediately", Command::Exit),
];

fn command_for_token(token: &str) -> Option<Command> {
    if !token.starts_with('/') {
        return None;
    }
    if let Some(letter) = parse_drive_directive(token) {
        return Some(Command::Scope(SearchScope::Drive(letter)));
    }
    let (name, value) = token
        .split_once(':')
        .map_or((token, None), |(name, value)| (name, Some(value)));
    let item = COMMANDS
        .iter()
        .find(|item| item.command.eq_ignore_ascii_case(name))?;
    match value {
        None => Some(item.action.clone()),
        Some(value) if matches!(item.action, Command::Rows(_)) => {
            Some(Command::Rows(value.parse().ok()))
        }
        Some(_) => None,
    }
}

pub(crate) struct ParsedDirective {
    pub(crate) command: Option<Command>,
    pub(crate) clean_query: String,
}

pub(crate) fn parse_scope_directive(input: &str) -> ParsedDirective {
    let mut command: Option<Command> = None;
    let mut clean_query = String::new();
    let mut latest_requested = false;
    let mut latest_window = None;
    let mut tokens = input.split_whitespace();

    while let Some(token) = tokens.next() {
        if let Some(mut action) = command_for_token(token) {
            match &mut action {
                Command::Rows(rows) if !token.contains(':') => {
                    if let Some(value) = tokens.next() {
                        *rows = value.parse().ok();
                    } else if matches!(command, Some(Command::Rows(_))) {
                        // A trailing /rows has no value to replace an earlier one.
                        continue;
                    }
                }
                Command::Latest(_) => latest_requested = true,
                _ => {}
            }
            if command
                .as_ref()
                .is_none_or(|current| action.priority() <= current.priority())
            {
                command = Some(action);
            }
            continue;
        }
        if token.starts_with('/') {
            continue;
        }
        if latest_requested && latest_window.is_none() {
            if let Some(seconds) = parse_latest_window_token(token) {
                latest_window = Some(seconds);
                continue;
            }
        }
        if !clean_query.is_empty() {
            clean_query.push(' ');
        }
        clean_query.push_str(token);
    }
    if let Some(Command::Latest(window)) = &mut command {
        *window = latest_window;
    }
    ParsedDirective {
        command,
        clean_query,
    }
}

pub(crate) fn matching_commands(
    input: &str,
    tracking_enabled: bool,
) -> impl Iterator<Item = &'static CommandMenuItem> + '_ {
    let trimmed = input.trim_start();
    let (items, prefix) = if trimmed.starts_with('/') {
        (COMMANDS, trimmed.split_whitespace().next().unwrap_or(""))
    } else {
        (&[][..], "")
    };
    let drive = parse_drive_directive(prefix).is_some();
    items.iter().filter(move |item| {
        item.action.visible(tracking_enabled)
            && (item
                .command
                .get(..prefix.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
                || (drive && matches!(item.action, Command::Scope(SearchScope::Drive(_)))))
    })
}

pub(crate) fn command_menu_items(
    input: &str,
    tracking_enabled: bool,
) -> Vec<&'static CommandMenuItem> {
    matching_commands(input, tracking_enabled).collect()
}

pub(crate) fn apply_command_choice(raw_query: &str, command: &str) -> String {
    let mut query = String::with_capacity(command.len() + 1 + raw_query.len());
    query.push_str(command);
    query.push(' ');
    for (index, token) in raw_query.split_whitespace().skip(1).enumerate() {
        if index > 0 {
            query.push(' ');
        }
        query.push_str(token);
    }
    query
}

fn parse_drive_directive(token: &str) -> Option<char> {
    let bytes = token.as_bytes();
    if bytes.len() == 3 && bytes[0] == b'/' && bytes[2] == b':' && bytes[1].is_ascii_alphabetic() {
        Some((bytes[1] as char).to_ascii_uppercase())
    } else {
        None
    }
}

fn parse_latest_window_token(token: &str) -> Option<i64> {
    let trimmed = token.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }

    let split_at = trimmed
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(trimmed.len());
    if split_at == 0 || split_at == trimmed.len() {
        return None;
    }

    let value = trimmed[..split_at].parse::<i64>().ok()?;
    if value <= 0 {
        return None;
    }

    let unit = &trimmed[split_at..];
    let factor = match unit {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => 86_400,
        _ => return None,
    };

    Some(value.saturating_mul(factor))
}

pub(crate) fn format_latest_window(secs: i64) -> String {
    if secs % 86_400 == 0 {
        format!("{}d", secs / 86_400)
    } else if secs % 3600 == 0 {
        format!("{}h", secs / 3600)
    } else if secs % 60 == 0 {
        format!("{}m", secs / 60)
    } else {
        format!("{}s", secs)
    }
}

pub(crate) fn is_exact_directive_token(token: &str, tracking_enabled: bool) -> bool {
    command_for_token(token).is_some_and(|action| action.visible(tracking_enabled))
}

pub(crate) fn scope_arg_value(scope: &SearchScope) -> String {
    scope.label()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_drive_scope_and_query() {
        let parsed = parse_scope_directive("/d: readme");
        assert_eq!(
            parsed.command,
            Some(Command::Scope(SearchScope::Drive('D')))
        );
        assert_eq!(parsed.clean_query, "readme");
    }

    #[test]
    fn parses_latest_window() {
        let parsed = parse_scope_directive("/latest 30sec");
        assert_eq!(parsed.command, Some(Command::Latest(Some(30))));
    }

    #[test]
    fn parses_result_rows() {
        let parsed = parse_scope_directive("/rows 40");
        assert_eq!(parsed.command, Some(Command::Rows(Some(40))));

        let parsed = parse_scope_directive("/rows:32");
        assert!(is_exact_directive_token("/rows:32", false));
        assert_eq!(parsed.command, Some(Command::Rows(Some(32))));
    }

    #[test]
    fn menu_and_exact_tokens_agree_on_visibility_and_aliases() {
        for tracking in [false, true] {
            let menu = command_menu_items("/", tracking);
            assert_eq!(menu.len(), if tracking { 16 } else { 14 });
            for entry in menu {
                assert!(is_exact_directive_token(entry.command, tracking));
                assert_eq!(
                    parse_scope_directive(entry.command).command.as_ref(),
                    Some(&entry.action)
                );
            }
        }
        assert!(!is_exact_directive_token("/LAST", false));
        assert!(command_menu_items(" /lat", false).is_empty());
        assert_eq!(command_menu_items(" /La", true).len(), 2);
        assert_eq!(command_menu_items("/D: readme", false)[0].command, "/x:");
        assert!(command_menu_items("/é", true).is_empty());
        assert_eq!(apply_command_choice(" /a", "/all"), "/all ");
        assert_eq!(
            apply_command_choice(" /a  Read   Me", "/all"),
            "/all Read Me"
        );
    }

    #[test]
    fn command_priority_is_independent_of_token_order() {
        let tokens = [
            "/testprogress",
            "/exit",
            "/up",
            "/last",
            "/track",
            "/fullscreen",
            "/fullheight",
            "/rows:12",
            "/gpu",
            "/soft",
            "/about",
            "/reindex",
            "/all",
        ];
        for pair in tokens.windows(2) {
            let expected = parse_scope_directive(pair[0]).command;
            for input in [pair.join(" "), format!("{} {}", pair[1], pair[0])] {
                assert_eq!(parse_scope_directive(&input).command, expected, "{input}");
            }
        }
        let parsed = parse_scope_directive("/all Some /entire /unknown /f: File");
        assert_eq!(
            parsed.command,
            Some(Command::Scope(SearchScope::Drive('F')))
        );
        assert_eq!(parsed.clean_query, "Some File");
    }

    #[test]
    fn arguments_are_consumed_once_and_leave_other_terms_intact() {
        let parsed = parse_scope_directive("3h /LAST note 2Min /latest 1s");
        assert_eq!(parsed.command, Some(Command::Latest(Some(120))));
        assert_eq!(parsed.clean_query, "3h note 1s");
        let parsed = parse_scope_directive("/rows /exit Keep");
        assert_eq!(parsed.command, Some(Command::Rows(None)));
        assert_eq!(parsed.clean_query, "Keep");
        let parsed = parse_scope_directive("/rows:15 /ROWS 22 /rows");
        assert_eq!(parsed.command, Some(Command::Rows(Some(22))));
    }
}
