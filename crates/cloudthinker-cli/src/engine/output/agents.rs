use cloudthinker_client::{AgentChatSelection, AgentView};

use crate::engine::render::{self, TableSpec};

use super::{emit_json, progress, terminal_text, write_line};

pub fn emit_agents(agents: &[AgentView], json: bool) -> Result<(), String> {
    let spec = TableSpec {
        name: "agents",
        columns: &["AGENT ID", "ALIAS", "TYPE", "ACTIVE", "CHAT", "NAME"],
        rows: agents
            .iter()
            .map(|agent| {
                vec![
                    agent.id.to_string(),
                    terminal_text(&agent.alias),
                    agent.agent_type.label().into(),
                    agent.is_active.to_string(),
                    agent.chat_selection.label().into(),
                    terminal_text(&agent.name),
                ]
            })
            .collect(),
        total: None,
        empty_hint: "No agents in this workspace. Check your selected workspace with cloudthinker whoami.",
    };
    render::render_list(&spec, &agents, json)?;
    if !agents.is_empty()
        && !json
        && !render::current().quiet
        && render::current().format.is_none()
    {
        progress("Use an eligible custom agent UUID or alias with `cloudthinker chat --agent <id-or-alias>`.");
    }
    Ok(())
}

pub fn emit_agent(agent: &AgentView, json: bool) -> Result<(), String> {
    if json {
        return emit_json(agent);
    }
    let mut out = std::io::stdout().lock();
    let lines = [
        format!("agent:       {}", agent.id),
        format!("alias:       {}", terminal_text(&agent.alias)),
        format!("name:        {}", terminal_text(&agent.name)),
        format!("type:        {}", agent.agent_type.label()),
        format!("active:      {}", agent.is_active),
        format!("chat:        {}", agent.chat_selection.label()),
        format!("description: {}", terminal_text(&agent.description)),
    ];
    for line in lines {
        write_line(&mut out, &line)?;
    }
    if agent.description_truncated {
        write_line(
            &mut out,
            "Description truncated; open Agents in the browser for more.",
        )?;
    }
    let hint = match agent.chat_selection {
        AgentChatSelection::Eligible => format!(
            "Select with chat --agent {}. Chat checks access and runtime requirements.",
            agent.id
        ),
        AgentChatSelection::Inactive => {
            "Activate this custom agent in the browser before using chat --agent.".into()
        }
        AgentChatSelection::Default => {
            "Use chat without --agent for the default agent. Explicit selection requires a custom agent."
                .into()
        }
    };
    write_line(&mut out, &hint)
}
