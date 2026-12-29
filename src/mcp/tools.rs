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
            "description": "Read id or [ids]; memories: kind=chunk.",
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
            "description": "Health, stats, or export.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "op": {"type": "string", "enum": ["health", "stats", "export"], "default": "health"}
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
                    "limit": {"type": "integer"}
                }
            }
        },
        {
            "name": "footnote_remember",
            "description": "Save memories:[{text,kind,scope,observed_at}]; scope: <project>|user|personal.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "memories": {"type": "array", "maxItems": 50, "items": {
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
            "description": "Hide memory by id.",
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
            "description": "Task-tier model router.",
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
            "description": "Code graph & search.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "op": {"type": "string", "enum": ["symbol", "read", "impact", "trace", "outline", "unresolved", "map", "io", "dead", "stack", "frame", "refactor", "search", "orientation"], "default": "symbol"},
                    "target": {"type": ["string", "array"], "items": {"type": "string"}},
                    "to": {"type": "string"},
                    "kind": {"type": "string", "enum": ["rename", "move", "dissolve"]},
                    "base": {"type": "string"},
                    "body": {"type": "boolean"},
                    "callers": {"type": "boolean"},
                    "cut": {"type": "boolean"},
                    "targeted": {"type": "boolean"},
                    "depth": {"type": "integer"},
                    "root": {"type": "string"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "search: max 50"}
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

/// What the server knows about a tool by name, listed or not.
pub(super) struct ToolSpec {
    name: &'static str,
    /// The product whose switch gates it; `None` follows the kind of database served.
    pub(super) product: Option<&'static str>,
    /// Whether this build can run it.
    pub(super) available: bool,
    /// Only the local CLI, hooks and window may call it.
    pub(super) internal_only: bool,
    /// Argument keys of a tool `tools/list` does not describe. `footnote_route_outcome` keeps its own allowlist, so
    /// it can give its specific error for estimated-cost fields.
    pub(super) unlisted_args: Option<&'static [&'static str]>,
}

const fn spec(name: &'static str, product: Option<&'static str>, available: bool) -> ToolSpec {
    ToolSpec {
        name,
        product,
        available,
        internal_only: false,
        unlisted_args: None,
    }
}

impl ToolSpec {
    const fn internal(mut self) -> Self {
        self.internal_only = true;
        self
    }

    const fn unlisted(mut self, args: &'static [&'static str]) -> Self {
        self.unlisted_args = Some(args);
        self
    }
}

const CODE: Option<&str> = Some("code");
const MEMORY: Option<&str> = Some("memory");
const ROUTING: Option<&str> = Some("routing");
const HAS_CODE: bool = cfg!(feature = "code");
const HAS_MEMORY: bool = cfg!(feature = "memory");
const HAS_SKILLS: bool = cfg!(all(feature = "memory", feature = "library"));

const TOOL_REGISTRY: &[ToolSpec] = &[
    spec("footnote_route", ROUTING, true),
    spec("footnote_route_outcome", ROUTING, true),
    spec("footnote_recall", None, true).unlisted(&["rerank_pool", "reranker"]),
    spec("footnote_get", None, true),
    spec("footnote_get_record", None, true).unlisted(&["id"]),
    spec("footnote_info", None, true).unlisted(&["format"]),
    spec("footnote_stats", None, true).unlisted(&[]),
    spec("footnote_health", None, true).unlisted(&[]),
    spec("footnote_wake_up", None, true),
    spec("footnote_propose", None, true).unlisted(&["payload"]),
    spec("footnote_export", None, true).unlisted(&["format"]),
    spec("footnote_pack", MEMORY, true),
    spec("footnote_find", None, true)
        .internal()
        .unlisted(&["allow_live_fetch", "limit", "query"]),
    spec("footnote_memory_recall", MEMORY, HAS_MEMORY)
        .internal()
        .unlisted(&[
            "anchors",
            "infer_tags",
            "limit",
            "min_rerank_logit",
            "model",
            "per_session",
            "project",
            "query",
            "rerank_pool",
            "reranker",
            "tags",
        ]),
    spec("footnote_remember", MEMORY, HAS_MEMORY),
    spec("footnote_forget", MEMORY, HAS_MEMORY),
    spec("footnote_tag", MEMORY, HAS_MEMORY),
    spec("footnote_skill_edit", MEMORY, HAS_SKILLS),
    spec("footnote_skills_suggest", MEMORY, HAS_SKILLS)
        .internal()
        .unlisted(&["model", "project", "query", "seen"]),
    spec("footnote_code", CODE, HAS_CODE).unlisted(&["path", "confidence", "status", "offset"]),
    spec("footnote_code_sync_queue", CODE, HAS_CODE)
        .internal()
        .unlisted(&["root"]),
    spec("footnote_edit_impact", CODE, HAS_CODE).unlisted(&[
        "anchor",
        "dependents_limit",
        "root",
        "sites",
        "plans",
        "memory_anchor",
        "shown",
    ]),
];

pub(super) fn tool_spec(name: &str) -> Option<&'static ToolSpec> {
    TOOL_REGISTRY.iter().find(|t| t.name == name)
}
