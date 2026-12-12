//! ACP v2 斜杠命令目录（`availableCommands`）与本地内建命令（`/compact`）。

use std::collections::HashSet;
use std::path::PathBuf;

use agent_client_protocol::v2::schema;
use cordis::Context;
use mizar_skills::{SkillLookupOptions, SkillRegistry};

pub const COMPACT_COMMAND: &str = "compact";

/// 聚合内建命令（`/compact`）与工作区 `SkillRegistry` 技能列表，保证命令名唯一。
pub async fn build_available_commands(
    ctx: &Context,
    cwd: PathBuf,
) -> Vec<schema::AvailableCommand> {
    let mut seen = HashSet::new();
    let mut commands = Vec::new();

    seen.insert(COMPACT_COMMAND.to_owned());
    commands.push(schema::AvailableCommand::Command(
        schema::Command::new(
            COMPACT_COMMAND,
            "Compact conversation history into a concise checkpoint summary",
        )
        .input(schema::AvailableCommandInput::Text(
            schema::TextCommandInput::new("optional focus instructions"),
        )),
    ));

    if let Some(registry) = ctx.get::<SkillRegistry>("skills") {
        let opts = SkillLookupOptions {
            cwd: Some(cwd),
            ..SkillLookupOptions::default()
        };
        for skill in registry.list(opts).await {
            if seen.insert(skill.name.clone()) {
                let mut cmd = schema::Command::new(skill.name, skill.description);
                cmd = cmd.input(schema::AvailableCommandInput::Text(
                    schema::TextCommandInput::new("optional arguments"),
                ));
                commands.push(schema::AvailableCommand::Command(cmd));
            }
        }
    }

    commands
}

/// 解析 `/compact [focus]` 本地命令。
pub fn parse_compact_command(input: &str) -> Option<Option<String>> {
    let trimmed = input.trim();
    if trimmed == "/compact" {
        return Some(None);
    }
    let rest = trimmed.strip_prefix("/compact ")?;
    let focus = rest.trim();
    if focus.is_empty() {
        Some(None)
    } else {
        Some(Some(focus.to_owned()))
    }
}
