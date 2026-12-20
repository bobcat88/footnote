//! MCP tool JSON schema definitions.

use serde_json::{Value, json};

pub(super) fn tool_definitions() -> Value {
    #[allow(unused_mut)]
    let mut tools = json!([
        {
            "name": "footnote_recall",
            "description": "Search Memory (all=true: +Library, code).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "all": {"type": "boolean"},
                    "mode": {"type": "string", "enum": ["lexical", "hybrid"]},
                    "limit": {"type": "integer"},
                    "technology": {"type": "string"},
                    "project": {"type": "string"},
                    "tested_version": {"type": "string"},
                    "status": {"type": "string", "enum": ["proposal", "validated", "superseded"]},
                    "tags": {"type": "array", "items": {"type": "string"}},
                    "per_source": {"type": "integer"},
                    "per_session": {"type": "integer"},
                    "model": {"type": ["string", "array"], "items": {"type": "string"}},
                    "verbose": {"type": "boolean"}
                },
                "required": ["query"]
            }
        },
        {
            "name": "footnote_get",
            "description": "Read chunks or records by id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {"type": ["integer", "array"], "items": {"type": "integer"}},
                    "kind": {"type": "string", "enum": ["chunk", "record"]},
                    "full": {"type": "boolean"},
                    "verbose": {"type": "boolean"}
                },
                "required": ["id"]
            }
        },
        {
            "name": "footnote_info",
            "description": "Index health, stats, or metadata export.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "op": {"type": "string", "enum": ["health", "stats", "export"], "default": "health"},
                    "format": {"const": "json"}
                }
            }
        },
        {
            "name": "footnote_wake_up",
            "description": "Project/corpus startup pack.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": {"type": "string"},
                    "limit": {"type": "integer", "default": 5}
                }
            }
        },
        {
            "name": "footnote_remember",
            "description": "Save memories (scope: repo|user|personal).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "memories": {"type": "array", "items": {
                        "type": "object",
                        "properties": {
                            "text": {"type": "string"},
                            "kind": {"type": "string", "enum": ["preference", "fact", "fix", "session"]},
                            "scope": {"type": "string"},
                            "observed_at": {"type": "string"},
                            "session": {"type": "string"},
                            "supersedes": {"type": "integer"},
                            "tags": {"type": "array", "items": {"type": "string"}},
                            "code": {"type": "array", "items": {"type": "string"}}
                        },
                        "required": ["text", "kind", "scope", "observed_at"]
                    }},
                    "model": {"type": ["string", "array"], "items": {"type": "string"}}
                },
                "required": ["memories"]
            }
        },
        {
            "name": "footnote_forget",
            "description": "Hide memory from recall by id.",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "integer"}},
                "required": ["id"]
            }
        },
        {
            "name": "footnote_tag",
            "description": "Add/remove tags by id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {"type": "integer"},
                    "add": {"type": "array", "items": {"type": "string"}},
                    "remove": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["id"]
            }
        },
        {
            "name": "footnote_route",
            "description": "Advisory task-tier model router.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": {"type": "string"},
                    "provider": {"type": "string"},
                    "tier": {"type": "string", "enum": ["mechanical", "executor", "reasoning"]},
                    "task_class": {"type": "string"},
                    "seat": {"type": "string"},
                    "used_model": {"type": "string"},
                    "pinned": {"type": "string"},
                    "security": {"type": "boolean"},
                    "destructive": {"type": "boolean"},
                    "review": {"type": "boolean"}
                },
                "required": ["task"]
            }
        },
        {
            "name": "footnote_pack",
            "description": "Bounded context packet.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": {"type": "string"},
                    "root": {"type": "string"},
                    "files": {"type": "array", "items": {"type": "string"}},
                    "project": {"type": "string"},
                    "budget": {"type": "integer"},
                    "format": {"type": "string", "enum": ["markdown", "json"]}
                },
                "required": ["task"]
            }
        }
    ]);
    #[cfg(feature = "code")]
    if let Some(list) = tools.as_array_mut() {
        list.push(json!({
            "name": "footnote_code",
            "description": "Code graph & batch search.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "op": {"type": "string", "enum": ["symbol", "read", "impact", "outline", "unresolved", "map", "io", "dead", "stack", "frame", "refactor", "search", "orientation"], "default": "symbol"},
                    "target": {"type": ["string", "array"], "items": {"type": "string"}},
                    "to": {"type": "string"},
                    "kind": {"type": "string", "enum": ["rename", "move", "dissolve"]},
                    "base": {"type": "string"},
                    "body": {"type": "boolean"},
                    "callers": {"type": "boolean"},
                    "targeted": {"type": "boolean"},
                    "depth": {"type": "integer"},
                    "root": {"type": "string"},
                    "limit": {"type": "integer"}
                }
            }
        }));
    }
    // A build without Footnote Memory does not offer its write tools.
    #[cfg(not(feature = "memory"))]
    if let Some(list) = tools.as_array_mut() {
        list.retain(|t| {
            !matches!(
                t["name"].as_str(),
                Some("footnote_remember" | "footnote_forget" | "footnote_tag")
            )
        });
    }
    tools
}
