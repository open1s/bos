//! The baseline policy shipped in-tree.

use super::set::PolicySource;

/// The shipped baseline Rego module.
pub const BASELINE_POLICY_REGO: &str = r#"package policy.baseline

# The baseline answers every action. A workspace policy may narrow these
# answers; it can never widen one, because this module is always evaluated too.
# Each verdict is an else chain, so the first matching branch decides and the
# engine does not evaluate the rest.

# rule: capability-granted
verdict := {"allow": true, "rule": "capability-granted"} if {
    input.action == "capability"
    gated_capability(input.tool)
    data.permission != "read-only"
# rule: capability-read-only
} else := {"allow": false, "rule": "capability-read-only", "reason": "the effective permission does not grant this tool"} if {
    input.action == "capability"
    gated_capability(input.tool)
# rule: capability-unknown
} else := {"allow": false, "rule": "capability-unknown", "reason": "no capability rule grants this tool"} if {
    input.action == "capability"
# rule: read-inside-workspace
} else := {"allow": true, "rule": "read-inside-workspace"} if {
    input.action == "read"
    inside_path(input.target.path)
# rule: read-full-access
} else := {"allow": true, "rule": "read-full-access"} if {
    input.action == "read"
    data.permission == "danger-full-access"
# rule: read-outside-workspace
} else := {"allow": false, "rule": "read-outside-workspace", "reason": "reads are confined to the workspace"} if {
    input.action == "read"
# rule: write-forbidden-directory
} else := {"allow": false, "rule": "write-forbidden-directory", "reason": "writes into .bsh or .git internals are forbidden"} if {
    input.action == "write"
    forbidden_path(input.target.path)
# rule: write-inside-workspace
} else := {"allow": true, "rule": "write-inside-workspace"} if {
    input.action == "write"
    inside_path(input.target.path)
# rule: write-full-access
} else := {"allow": true, "rule": "write-full-access"} if {
    input.action == "write"
    data.permission == "danger-full-access"
# rule: write-outside-workspace
} else := {"allow": false, "rule": "write-outside-workspace", "reason": "writes are confined to the workspace"} if {
    input.action == "write"
# rule: egress-port-not-allowed
} else := {"allow": false, "rule": "egress-port-not-allowed", "reason": "the destination port is outside the egress port list"} if {
    input.action == "egress"
    not port_allowed(input.target.port)
# rule: egress-path-denied
# A path rule is only decided where the transport SAW a path. input.target.path
# is null for a CONNECT tunnel, and the guard keeps a null from matching.
} else := {"allow": false, "rule": "egress-path-denied", "reason": "the URL path is on the egress deny list"} if {
    input.action == "egress"
    path_denied(input.target.path)
# rule: egress-unrestricted
} else := {"allow": true, "rule": "egress-unrestricted"} if {
    input.action == "egress"
    data.egress_unrestricted
# rule: egress-host-allowlisted
} else := {"allow": true, "rule": "egress-host-allowlisted"} if {
    input.action == "egress"
    egress_host_allowed(input.target.host)
# rule: egress-allowlisted
} else := {"allow": true, "rule": "egress-allowlisted"} if {
    input.action == "egress"
    egress_allowed(input.target.ip)
# rule: egress-not-allowlisted
} else := {"allow": false, "rule": "egress-not-allowlisted", "reason": "the resolved address is not on the egress allowlist"} if {
    input.action == "egress"
# rule: spawn-shell-in-workspace
} else := {"allow": true, "rule": "spawn-shell-in-workspace"} if {
    input.action == "spawn"
    input.tool == "bash"
    input.target.path == data.workspace_root
# rule: spawn-mcp
} else := {"allow": true, "rule": "spawn-mcp"} if {
    input.action == "spawn"
    input.tool == "mcp"
    input.target.kind == "path"
# rule: spawn-subagent
} else := {"allow": true, "rule": "spawn-subagent"} if {
    input.action == "spawn"
    input.tool == "spawn_agent"
# rule: spawn-job-control
} else := {"allow": true, "rule": "spawn-job-control"} if {
    input.action == "spawn"
    input.tool == "kill_job"
# rule: spawn-shell-full-access
} else := {"allow": true, "rule": "spawn-shell-full-access"} if {
    input.action == "spawn"
    input.tool == "bash"
    data.permission == "danger-full-access"
# rule: spawn-not-allowed
} else := {"allow": false, "rule": "spawn-not-allowed", "reason": "this process may not be spawned"} if {
    input.action == "spawn"
# rule: default-deny
} else := {"allow": false, "rule": "default-deny", "reason": "no policy rule permits this action"}

# The tools whose registration asks the capability question. The permission
# string is data, not a Rego constant, so a preset ceiling and the session mode
# are already folded into data.permission by the host.
gated_capability(tool) if {
    some gated in ["run_in_background", "poll_job", "list_jobs", "kill_job", "spawn_agent"]
    tool == gated
}

# One comparison covers the root itself and every descendant: appending a
# slash makes the root match its own prefix, and data.workspace_prefix ends in
# "/" (a root of "/" stays "/").
inside_path(path) if {
    data.workspace_prefix != ""
    startswith(concat("", [path, "/"]), data.workspace_prefix)
}

# A path with "/.git/" or "/.bsh/" anywhere is inside those directories. The
# appended slash makes the directory itself match too.
forbidden_path(path) if {
    contains(concat("", [path, "/"]), "/.git/")
}

forbidden_path(path) if {
    contains(concat("", [path, "/"]), "/.bsh/")
}

# The unit is the resolved IP. The hostname is a hint only, so a name that
# rebinds to another address cannot ride an allowlist entry.
egress_allowed(ip) if {
    some entry in data.egress_allowlist
    entry == ip
}

egress_allowed(ip) if {
    some entry in data.egress_allowlist
    contains(entry, "/")
    net.cidr_contains(entry, ip)
}

# An empty port list means any port. A target whose port is unknown fails a
# non-empty list, so a request that does not state its port is refused rather
# than waved through a restriction it cannot be checked against.
port_allowed(_port) if {
    count(data.egress_ports) == 0
}

port_allowed(port) if {
    some allowed in data.egress_ports
    allowed == port
}

# A URL path is denied when it starts with an entry of data.egress_deny_paths.
# The null guard is the TLS tunnel: a CONNECT request never saw the path, so a
# path rule must not match it.
path_denied(path) if {
    path != null
    some prefix in data.egress_deny_paths
    startswith(path, prefix)
}

# A hostname rule is the WEAKER door and is named as such: it survives a DNS
# rebind, because the name is what the policy saw. It exists for a policy that
# names a service rather than an address; the address rule below is the
# stronger one, and the kernel-level gates use it.
egress_host_allowed(host) if {
    some entry in data.egress_hosts
    host_matches(lower(host), lower(entry))
}

host_matches(host, entry) if {
    entry == host
}

host_matches(host, entry) if {
    startswith(entry, "*.")
    endswith(host, substring(entry, 1, -1))
}
"#;

/// The baseline as a [`PolicySource`], ready for
/// [`crate::policy::PolicySet::compile`].
pub fn baseline_source() -> PolicySource {
    PolicySource::new("baseline", BASELINE_POLICY_REGO)
}

/// The preset path-scope module: enforced only when the preset declares a
/// read, write or deny scope. It may only narrow the baseline.
pub const PRESET_SCOPE_REGO: &str = r#"package policy.preset_scope

# rule: preset-deny-path
verdict := {"allow": false, "rule": "preset-deny-path", "reason": "the path is on the preset's deny list"} if {
    input.target.kind == "path"
    denied_path(input.target.path)
# rule: preset-read-scope
} else := {"allow": false, "rule": "preset-read-scope", "reason": "the path is outside the preset's read scope"} if {
    input.action == "read"
    input.target.kind == "path"
    data.preset_scope.read_restricted
    not read_allowed(input.target.path)
# rule: preset-write-scope
} else := {"allow": false, "rule": "preset-write-scope", "reason": "the path is outside the preset's write scope"} if {
    input.action == "write"
    data.preset_scope.write_restricted
    not write_allowed(input.target.path)
} else := {"allow": true}

denied_path(path) if {
    some root in data.preset_scope.deny_roots
    path_under(path, root)
}

read_allowed(path) if {
    some root in data.preset_scope.read_roots
    path_under(path, root)
}

write_allowed(path) if {
    some root in data.preset_scope.write_roots
    path_under(path, root)
}

path_under(path, root) if {
    root == "/"
    startswith(path, "/")
}

path_under(path, root) if {
    root != "/"
    root != ""
    startswith(concat("", [path, "/"]), concat("", [root, "/"]))
}
"#;

/// The preset egress-scope module: enforced only when the preset declares an
/// egress list (`data.preset_egress.restricted`). It NARROWS the workspace
/// policy, so the two are intersected: an entry must satisfy the preset's own
/// rules AND the baseline's. A declared EMPTY list denies every address, host
/// and port, which is the preset saying "no network".
pub const PRESET_EGRESS_REGO: &str = r#"package policy.preset_egress

# Two named refusals so a reader learns WHICH dimension of the preset refused:
# the port list first (it constrains both doors), then the address and hostname
# doors together. Each repeats the preset id, so the audit and the refusal both
# name the preset that decided as well as the rule.
# rule: preset-egress-port-not-allowed
verdict := {"allow": false, "rule": "preset-egress-port-not-allowed", "reason": preset_refusal(" allows only its listed ports")} if {
    input.action == "egress"
    data.preset_egress.restricted
    not preset_port_allowed(input.target.port)
# rule: preset-egress-not-allowed
} else := {"allow": false, "rule": "preset-egress-not-allowed", "reason": preset_refusal(" does not allow this destination")} if {
    input.action == "egress"
    data.preset_egress.restricted
    not allowed
} else := {"allow": true}

# The reason names the preset that decided, so a refusal and its audit row both
# say WHICH preset refused and not only which rule. A decision with no preset
# named (an empty input.preset) falls back to the rule-level wording rather than
# printing an empty name.
preset_refusal(tail) := concat("", ["preset '", input.preset, "'", tail]) if {
    input.preset != ""
}

preset_refusal(_tail) := "the preset's egress scope refuses this destination" if {
    input.preset == ""
}

# Allowed when the preset declared at least one rule AND every declared
# dimension is satisfied: the port list constrains both doors, and the address
# and hostname rules are alternative doors.
#
# The `declares_anything` term is what makes a DECLARED EMPTY list deny all. A
# declared empty list is the preset saying "no network"; without this term the
# per-dimension rules below would each read an empty list as "no constraint"
# and wave everything through.
allowed if {
    declares_anything
    preset_port_allowed(input.target.port)
    preset_door_allowed
}

declares_anything if {
    count(data.preset_egress.allowlist) > 0
}

declares_anything if {
    count(data.preset_egress.hosts) > 0
}

declares_anything if {
    count(data.preset_egress.ports) > 0
}

# A preset that declares no ports leaves the port dimension open.
preset_port_allowed(_port) if {
    count(data.preset_egress.ports) == 0
}

preset_port_allowed(port) if {
    some declared in data.preset_egress.ports
    declared == port
}

# A preset that declares no address and no hostname leaves the door open;
# otherwise one of the two doors must admit.
preset_door_allowed if {
    count(data.preset_egress.allowlist) == 0
    count(data.preset_egress.hosts) == 0
}

preset_door_allowed if {
    preset_address_allowed
}

preset_door_allowed if {
    preset_host_allowed
}

preset_address_allowed if {
    some entry in data.preset_egress.allowlist
    entry == input.target.ip
}

preset_address_allowed if {
    some entry in data.preset_egress.allowlist
    contains(entry, "/")
    net.cidr_contains(entry, input.target.ip)
}

# The hostname door is the weaker one and the hostname is a hint, not the unit
# the decision is made on: it is only consulted because the preset named it.
preset_host_allowed if {
    some entry in data.preset_egress.hosts
    preset_host_matches(lower(input.target.host), lower(entry))
}

preset_host_matches(host, entry) if {
    entry == host
}

preset_host_matches(host, entry) if {
    startswith(entry, "*.")
    endswith(host, substring(entry, 1, -1))
}
"#;

/// The preset scope module as a source.
pub fn preset_scope_source() -> PolicySource {
    PolicySource::new("preset-scope", PRESET_SCOPE_REGO)
}

/// The preset egress module as a source.
pub fn preset_egress_source() -> PolicySource {
    PolicySource::new("preset-egress", PRESET_EGRESS_REGO)
}

/// The session-permission module, generated for the EFFECTIVE level.
pub const SESSION_PERMISSION_REGO: &str = r#"package policy.session_permission

# The session tier, generated for the effective permission "{level}".
# It can only narrow the baseline: every module must allow.
# rule: session-read-only-write
verdict := {"allow": false, "rule": "session-read-only-write", "reason": "the session's effective permission is read-only"} if {
    session_read_only
    input.action == "write"
# rule: session-read-only-egress
} else := {"allow": false, "rule": "session-read-only-egress", "reason": "the session's effective permission is read-only"} if {
    session_read_only
    input.action == "egress"
# rule: session-read-only-spawn
} else := {"allow": false, "rule": "session-read-only-spawn", "reason": "the session's effective permission is read-only"} if {
    session_read_only
    input.action == "spawn"
} else := {"allow": true}

session_permission := "{level}"

# Anything that is not one of the two writable tiers is read-only. That
# includes an unknown string and the unprefixed template, so a module used
# without generation fails closed instead of allowing everything.
session_read_only if {
    session_permission != "workspace-write"
    session_permission != "danger-full-access"
}
"#;

/// The session tier as a source, generated for `permission`.
pub fn session_permission_source(permission: &str) -> PolicySource {
    let level = match permission.trim() {
        "danger-full-access" => "danger-full-access",
        "workspace-write" => "workspace-write",
        _ => "read-only",
    };
    PolicySource::new(
        "session-permission",
        SESSION_PERMISSION_REGO.replace("{level}", level),
    )
}

/// The preset permission module: read-only presets deny writes even when their
/// tool list or scope is absent, so the permission ceiling is a policy fact too.
pub const PRESET_PERMISSION_REGO: &str = r#"package policy.preset_permission

# rule: preset-read-only
verdict := {"allow": false, "rule": "preset-read-only", "reason": "this preset's permission ceiling is read-only"} if {
    data.preset_permission == "read-only"
    input.action == "write"
} else := {"allow": true}
"#;

/// The preset permission module as a source.
pub fn preset_permission_source() -> PolicySource {
    PolicySource::new("preset-permission", PRESET_PERMISSION_REGO)
}
