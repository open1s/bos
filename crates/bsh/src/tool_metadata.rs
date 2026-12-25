//! Declared capability metadata for the built-in tools the host composes.

use agent::tools::ToolMetadata;

/// The declaration for one built-in tool, or None when the name is not a
/// built-in this host composes.
pub(crate) fn builtin_metadata(name: &str) -> Option<ToolMetadata> {
    let metadata = match name {
        "codel" => read_only("fs.read:workspace"),
        "bash" | "run_code" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("high")
            .with_side_effects(["process", "write", "network"])
            .with_permissions(["proc.spawn", "fs.write:workspace", "net.egress"])
            .with_timeout_ms(600_000),
        "glob" | "grep" | "read_file" | "read_files" | "list_dir" => read_only("fs.read:workspace"),
        "write_file" | "edit_file" | "patch" | "sed" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("medium")
            .with_side_effects(["write"])
            .with_permissions(["fs.write:workspace"]),
        "update_plan" => local("plan.write", "low"),
        "ask_user" => local("interaction.ask", "low"),
        "surface_catalogue" => read_only("surface.read"),
        "present_surface" | "patch_surface" | "close_surface" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("medium")
            .with_side_effects(["write"])
            .with_permissions(["surface.write"]),
        "list_schedules" => read_only("schedule.read"),
        "spawn_schedule" | "edit_schedule" | "kill_schedule" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("medium")
            .with_side_effects(["write"])
            .with_permissions(["schedule.write"]),
        "spawn_task" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("medium")
            .with_side_effects(["write", "spend"])
            .with_permissions(["task.write", "agent.spawn"]),
        "poll_task" => read_only("task.read"),
        "kill_task" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("medium")
            .with_side_effects(["write"])
            .with_permissions(["task.write"]),
        "poll_task_status" | "list_tasks" => read_only("task.read"),
        "spawn_task_graph" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("medium")
            .with_side_effects(["write", "spend", "spawn"])
            .with_permissions(["task.write", "agent.spawn"]),
        "spawn_task_retry" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("medium")
            .with_side_effects(["write", "spend"])
            .with_permissions(["task.write", "agent.spawn"]),
        "get_goal" => local("goal.read", "low"),
        "update_goal" => local("goal.write", "medium"),
        "web_search" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("medium")
            .with_side_effects(["network"])
            .with_permissions(["net.egress"]),
        "mcp_gateway" => ToolMetadata::new()
            .with_risk("medium")
            .with_side_effects(["network"])
            .with_permissions(["net.egress"]),
        "spawn_agent" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("high")
            .with_side_effects(["spend"])
            .with_permissions(["agent.spawn"]),
        // A follow-up is another child turn, so it costs a model run: the same
        // spend and the same spawn capability the first delegation declares.
        "send_agent_message" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("high")
            .with_side_effects(["spend"])
            .with_permissions(["agent.spawn"]),
        // Reading an inbox is a read: it drains mail addressed to this agent,
        // which is state of this conversation, not of the machine.
        "poll_inbox" => read_only("agent.read:inbox"),
        // Stopping a child signals a task this session owns: no spend, but a
        // process-level effect the audit must record.
        "kill_agent" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("low")
            .with_side_effects(["process"])
            .with_permissions(["agent.write:runs"]),
        "list_jobs" | "poll_job" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("low")
            .with_side_effects(["read"])
            .with_permissions(["proc.read:jobs"]),
        "kill_job" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("medium")
            .with_side_effects(["process"])
            .with_permissions(["proc.signal:jobs"]),
        "poll_federation_status" | "list_federation_peers" | "list_federation_capabilities" => {
            read_only("net.federation")
        }
        "spawn_federation_delegation" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("medium")
            .with_side_effects(["network", "write"])
            .with_permissions(["net.federation"])
            // Submission plus the bounded wait it is allowed to honour.
            .with_timeout_ms(90_000),
        "poll_federation_delegation" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("low")
            .with_side_effects(["network", "read"])
            .with_permissions(["net.federation"])
            // Long-polling a submitted delegation is a read, not a write.
            .with_timeout_ms(330_000),
        "kill_federation_delegation"
        | "poll_federation_peer_knowledge"
        | "kill_federation_peer_artifacts" => ToolMetadata::new()
            .with_version("1.0.0")
            .with_risk("medium")
            .with_side_effects(["network", "write"])
            .with_permissions(["net.federation"])
            .with_timeout_ms(30_000),
        _ => return None,
    };
    Some(metadata)
}

/// The declaration for a built-in, panicking when the name has none.
pub(crate) fn declared(name: &str) -> ToolMetadata {
    builtin_metadata(name)
        .unwrap_or_else(|| panic!("built-in tool {name} has no declared metadata"))
}

fn read_only(scope: &str) -> ToolMetadata {
    ToolMetadata::new()
        .with_version("1.0.0")
        .with_risk("low")
        .with_side_effects(["read"])
        .with_permissions([scope])
}

fn local(scope: &str, risk: &str) -> ToolMetadata {
    ToolMetadata::new()
        .with_version("1.0.0")
        .with_risk(risk)
        .with_side_effects(["write"])
        .with_permissions([scope])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_declared_builtin_names_a_version_and_a_risk() {
        for name in [
            "bash",
            "run_code",
            "codel",
            "glob",
            "grep",
            "read_file",
            "read_files",
            "write_file",
            "edit_file",
            "patch",
            "sed",
            "list_dir",
            "update_plan",
            "get_goal",
            "update_goal",
            "poll_job",
            "kill_job",
            "list_jobs",
            "send_agent_message",
            "poll_inbox",
            "kill_agent",
            "spawn_schedule",
            "list_schedules",
        ] {
            let metadata = builtin_metadata(name).unwrap_or_else(|| panic!("{name} is declared"));
            assert_eq!(metadata.version.as_deref(), Some("1.0.0"), "{name}");
            assert!(metadata.risk.is_some(), "{name}");
            assert!(!metadata.side_effects.is_empty(), "{name}");
        }
        assert!(builtin_metadata("mcp_github_create_issue").is_none());
    }
}
