//! The MCP prompts of `tablex-mcp` (`prompts/list`, `prompts/get`): a client that shows prompts (Claude
//! Code lists them as slash commands) offers `setup_agent_access`, which walks an agent through
//! changing how tablex asks about agent changes for the user, with no file to install. The text only
//! tells the agent how to use `get_agent_settings` and `update_agent_settings`; every rule (what
//! loosens, what the user must approve in the tablex app) is enforced there, not here.

use rmcp::model::{GetPromptResult, JsonObject, Prompt, PromptArgument, PromptMessage, Role};

/// The prompt's name.
pub const SETUP_AGENT_ACCESS: &str = "setup_agent_access";

/// The prompts offered, given a test of which tools are available: this one needs both settings
/// tools.
pub fn available(tool_offered: impl Fn(&str) -> bool) -> Vec<Prompt> {
    if !tool_offered("get_agent_settings") || !tool_offered("update_agent_settings") {
        return Vec::new();
    }
    vec![Prompt::new(
        SETUP_AGENT_ACCESS,
        Some("Change how tablex asks you about agent changes, for example \"don't ask me anything for queries on testing\". The agent reads your settings, proposes a plan, and you approve any loosening in the tablex app."),
        Some(vec![PromptArgument::new("goal")
            .with_title("What you want")
            .with_description("In your own words, e.g. \"never ask me on the testing databases\" or \"ask about every change on staging\". Leave empty to be asked.")
            .with_required(false)]),
    )
    .with_title("Set up agent access")]
}

/// The prompt `name` with `arguments`, or `None` for a name nobody offers.
pub fn get(name: &str, arguments: Option<&JsonObject>) -> Option<GetPromptResult> {
    if name != SETUP_AGENT_ACCESS {
        return None;
    }
    let goal = arguments
        .and_then(|arguments| arguments.get("goal"))
        .and_then(|goal| goal.as_str())
        .map(str::trim)
        .filter(|goal| !goal.is_empty())
        .map(|goal| goal.chars().take(500).collect::<String>());
    let wish = match goal {
        Some(goal) => format!("What the user wants: {goal}\n\n"),
        None => "The user did not say what they want yet: ask them in one short question.\n\n".to_owned(),
    };
    let text = format!(
        "{wish}Help the user change how tablex asks about agent changes. Follow these steps.\n\
1. Call get_agent_settings. It lists the global level, where questions go (ask_in), the wait limit, each connection type and sidebar folder with its level, and each connection with the level that applies, which layer it comes from (source: connection, folder, type or global), its agent access and its production databases.\n\
2. Map the user's words to targets by name: \"testing\", \"test\", \"QA\", \"staging\", \"dev\" are usually a connection type or a sidebar folder; match them against the names in step 1. If a word matches nothing, or matches more than one target, ask which one they mean instead of guessing.\n\
3. Prefer one change to a connection type or a sidebar folder over many changes to single connections; use a single connection only when the user names it.\n\
4. The levels: every (ask about every change), schema_and_dangerous (CREATE/ALTER and dangerous ones), dangerous (only dangerous ones, the default), never (ask about nothing; a dangerous change still needs dangerous=true, and read_write access is still needed). never is not allowed for the global level or for a Production type or connection. A folder or connection can also be default (follows the next layer). Agent access is off, schema, read or read_write; a change of data needs read_write.\n\
5. Tell the user the plan in plain words in this chat: for each target, what it is now and what it will be. Say which parts ask less or allow more (they need the user's approval in the tablex app) and which only ask more or allow less (applied at once). Wait for their yes.\n\
6. Call update_agent_settings once with everything: one call is one approval. If tablex is not running, ask the user to open it and call again. If they decline, tell them nothing changed and do not retry or reword it.\n\
7. Call get_agent_settings again and tell the user what is set now.\n\
Never touch a Production type or connection unless the user names it, and never set access higher than they asked."
    );
    Some(
        GetPromptResult::new(vec![PromptMessage::new_text(Role::User, text)])
            .with_description("Change how tablex asks about agent changes"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prompt_is_offered_only_with_both_tools_and_carries_the_goal() {
        assert!(available(|_| false).is_empty());
        assert!(available(|name| name == "get_agent_settings").is_empty());
        let prompts = available(|_| true);
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].name, SETUP_AGENT_ACCESS);
        let mut arguments = JsonObject::new();
        arguments.insert("goal".into(), "don't ask me on testing".into());
        let result = get(SETUP_AGENT_ACCESS, Some(&arguments)).unwrap();
        let text = format!("{:?}", result.messages);
        assert!(text.contains("don't ask me on testing") && text.contains("update_agent_settings"), "{text}");
        assert!(get(SETUP_AGENT_ACCESS, None).is_some());
        assert!(get("other", None).is_none());
    }
}
