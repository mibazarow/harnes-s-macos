//! Slash-command catalog and router ported from `Core/Commands`.

pub static COMMANDS: &[(&str, &str)] = &[
    ("/checkpoint", "Сжать историю в чекпоинт"),
    ("/clear", "Очистить видимый транскрипт, история остаётся"),
    ("/compact", "Запустить ручную компактацию"),
    ("/help", "Показать список команд"),
    ("/mcp", "Показать MCP-серверы"),
    ("/memory", "Показать статистику памяти"),
    ("/remember", "Быстро сохранить факт в память"),
    ("/search", "Найти по истории"),
    ("/secret", "Показать список секретов (маски)"),
    ("/skill", "Показать скиллы"),
    ("/skills", "Показать скиллы"),
    ("/stats", "Показать статистику"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandAction {
    Show(String),
    Remember(String),
    Search(String),
    Unknown(String),
}

pub fn route(input: &str) -> Option<CommandAction> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') { return None; }
    let mut parts = trimmed.splitn(3, char::is_whitespace);
    let command = parts.next().unwrap_or("").to_lowercase();
    let rest = trimmed[command.len()..].trim();
    match command.as_str() {
        "/help" => Some(CommandAction::Show(
            COMMANDS.iter().map(|(name, hint)| format!("{name} — {hint}")).collect::<Vec<_>>().join("\n"),
        )),
        "/remember" => Some(CommandAction::Remember(rest.to_string())),
        "/search" => Some(CommandAction::Search(rest.to_string())),
        "/memory" | "/stats" | "/secret" | "/skill" | "/skills" | "/mcp" | "/checkpoint" | "/clear" | "/compact" => {
            Some(CommandAction::Show(command))
        }
        _ => Some(CommandAction::Unknown(trimmed.to_string())),
    }
}
