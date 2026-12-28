use super::delta::{FileState, Limit, RECENT, unix};
use super::pricing::{Tokens, request};
use serde::Deserialize;
use serde_json::Value;

/// SIMD substring test for the readers' cheap pre-filters.
pub(super) fn has(line: &[u8], needle: &[u8]) -> bool {
    memchr::memmem::find(line, needle).is_some()
}

/// A scalar read the way `Value::as_str` / `Value::as_u64` / `Value::as_bool` read it: any other type counts as absent.
#[derive(Default)]
pub(super) enum Lax<'a> {
    Str(std::borrow::Cow<'a, str>),
    Num(u64),
    Bool(bool),
    #[default]
    Other,
}

impl<'de: 'a, 'a> Deserialize<'de> for Lax<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
        struct V<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> Visitor<'de> for V<'a> {
            type Value = Lax<'a>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_borrowed_str<E: Error>(self, s: &'de str) -> Result<Lax<'a>, E> {
                Ok(Lax::Str(s.into()))
            }
            fn visit_str<E: Error>(self, s: &str) -> Result<Lax<'a>, E> {
                Ok(Lax::Str(s.to_owned().into()))
            }
            fn visit_u64<E: Error>(self, n: u64) -> Result<Lax<'a>, E> {
                Ok(Lax::Num(n))
            }
            fn visit_i64<E: Error>(self, _: i64) -> Result<Lax<'a>, E> {
                Ok(Lax::Other)
            }
            fn visit_f64<E: Error>(self, _: f64) -> Result<Lax<'a>, E> {
                Ok(Lax::Other)
            }
            fn visit_bool<E: Error>(self, b: bool) -> Result<Lax<'a>, E> {
                Ok(Lax::Bool(b))
            }
            fn visit_unit<E: Error>(self) -> Result<Lax<'a>, E> {
                Ok(Lax::Other)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Lax<'a>, A::Error> {
                while a.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Lax::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Lax<'a>, A::Error> {
                while a.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Lax::Other)
            }
        }
        d.deserialize_any(V(std::marker::PhantomData))
    }
}

impl<'a> Lax<'a> {
    pub(super) fn str(self) -> Option<std::borrow::Cow<'a, str>> {
        match self {
            Lax::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Lax::Str(s) => Some(s),
            _ => None,
        }
    }
    pub(super) fn num(&self) -> u64 {
        match self {
            Lax::Num(n) => *n,
            _ => 0,
        }
    }
    pub(super) fn bool(&self) -> Option<bool> {
        match self {
            Lax::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

/// The few fields of a Claude Code line that `claude_line` reads. Everything else (the reply's `content`, often
/// hundreds of KB) is skipped by the parser without being built.
#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ClaudeLine<'a> {
    #[serde(borrow, rename = "type")]
    pub(super) kind: Lax<'a>,
    #[serde(borrow)]
    pub(super) timestamp: Lax<'a>,
    #[serde(borrow, rename = "requestId")]
    pub(super) request_id: Lax<'a>,
    #[serde(borrow)]
    pub(super) cwd: Lax<'a>,
    #[serde(borrow, rename = "gitBranch")]
    pub(super) git_branch: Lax<'a>,
    #[serde(borrow, rename = "agentId")]
    pub(super) agent_id: Lax<'a>,
    #[serde(borrow, rename = "agentType")]
    pub(super) agent_type: Lax<'a>,
    #[serde(borrow)]
    pub(super) subagent: Lax<'a>,
    #[serde(borrow, rename = "isSidechain")]
    pub(super) is_sidechain: Lax<'a>,
    #[serde(borrow)]
    pub(super) message: Option<ClaudeMessage<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ClaudeMessage<'a> {
    #[serde(borrow)]
    pub(super) id: Lax<'a>,
    #[serde(borrow)]
    pub(super) model: Lax<'a>,
    #[serde(borrow)]
    pub(super) usage: Option<ClaudeUsage<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ClaudeUsage<'a> {
    #[serde(borrow)]
    pub(super) input_tokens: Lax<'a>,
    #[serde(borrow)]
    pub(super) output_tokens: Lax<'a>,
    #[serde(borrow)]
    pub(super) cache_creation_input_tokens: Lax<'a>,
    #[serde(borrow)]
    pub(super) cache_read_input_tokens: Lax<'a>,
    #[serde(borrow)]
    pub(super) cache_creation: Option<ClaudeCacheCreation<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ClaudeCacheCreation<'a> {
    #[serde(borrow)]
    pub(super) ephemeral_1h_input_tokens: Lax<'a>,
}

/// What `claude_line` needs from one assistant line, from either reader.
pub(super) struct ClaudeReply {
    pub(super) key: String,
    pub(super) model: String,
    pub(super) timestamp: Option<String>,
    pub(super) tokens: Tokens,
}

pub(super) fn claude_tokens(input: u64, output: u64, read: u64, write: u64, w1h: u64) -> Tokens {
    Tokens {
        input,
        output,
        cache_read: read,
        cache_write_1h: w1h,
        cache_write_5m: write.saturating_sub(w1h),
        ..Default::default()
    }
}

/// The metadata of one Claude Code line, borrowed from either reader. A field that is not a JSON string (or, for the
/// two flags, not `true`) is absent.
struct ClaudeMetaView<'a> {
    cwd: Option<&'a str>,
    git_branch: Option<&'a str>,
    agent_type: Option<&'a str>,
    /// `subagent`: a name, or `true`.
    subagent_name: Option<&'a str>,
    subagent_flag: bool,
    agent_id: Option<&'a str>,
    is_sidechain: bool,
}

/// The order of the labels is part of the report output.
fn record_claude_meta(m: ClaudeMetaView<'_>, st: &mut FileState) {
    if let Some(s) = m.cwd {
        st.meta.set_cwd(s);
    }
    if let Some(s) = m.git_branch {
        st.meta.set_branch(s);
    }
    if let Some(s) = m.agent_type {
        st.meta.add_label(s);
    }
    if let Some(s) = m.subagent_name {
        st.meta.add_label("subagent");
        st.meta.add_label(s);
    } else if m.subagent_flag {
        st.meta.add_label("subagent");
    }
    if let Some(s) = m.agent_id
        && !s.trim().is_empty()
    {
        st.meta.add_label("subagent");
        st.meta.add_label(s);
    }
    if m.is_sidechain {
        st.meta.add_label("subagent");
    }
}

pub(super) fn record_claude_meta_typed(l: &ClaudeLine<'_>, st: &mut FileState) {
    let view = ClaudeMetaView {
        cwd: l.cwd.as_str(),
        git_branch: l.git_branch.as_str(),
        agent_type: l.agent_type.as_str(),
        subagent_name: l.subagent.as_str(),
        subagent_flag: l.subagent.bool() == Some(true),
        agent_id: l.agent_id.as_str(),
        is_sidechain: l.is_sidechain.bool() == Some(true),
    };
    record_claude_meta(view, st);
}

pub(super) fn record_claude_meta_value(v: &Value, st: &mut FileState) {
    let str_of = |key: &str| v.get(key).and_then(Value::as_str);
    let is_true = |key: &str| v.get(key).and_then(Value::as_bool) == Some(true);
    let view = ClaudeMetaView {
        cwd: str_of("cwd"),
        git_branch: str_of("gitBranch"),
        agent_type: str_of("agentType"),
        subagent_name: str_of("subagent"),
        subagent_flag: is_true("subagent"),
        agent_id: str_of("agentId"),
        is_sidechain: is_true("isSidechain"),
    };
    record_claude_meta(view, st);
}

pub(super) fn claude_has_meta(line: &[u8]) -> bool {
    has(line, b"\"cwd\"")
        || has(line, b"\"gitBranch\"")
        || has(line, b"\"agentType\"")
        || has(line, b"\"subagent\"")
        || has(line, b"\"agentId\"")
        || has(line, b"\"isSidechain\"")
}

/// The typed reader: `(reply, parsed)`. Records top-level metadata whenever the JSON parses as `ClaudeLine`;
/// returns `None` reply when not an assistant usage line so the `Value` fallback can decide odd shapes.
pub(super) fn claude_reply_typed(line: &[u8], st: &mut FileState) -> (Option<ClaudeReply>, bool) {
    let Ok(l) = serde_json::from_slice::<ClaudeLine>(line) else {
        return (None, false);
    };
    record_claude_meta_typed(&l, st);
    let reply = (|| {
        let m = l.message?;
        let u = m.usage?;
        let (kind, model, id) = (l.kind.str()?, m.model.str()?, m.id.str()?);
        if kind != "assistant" || model.starts_with('<') {
            return None;
        }
        let w1h = u
            .cache_creation
            .map_or(0, |c| c.ephemeral_1h_input_tokens.num());
        Some(ClaudeReply {
            key: format!("{id}|{}", l.request_id.str().unwrap_or_default()),
            model: model.into_owned(),
            timestamp: l.timestamp.str().map(std::borrow::Cow::into_owned),
            tokens: claude_tokens(
                u.input_tokens.num(),
                u.output_tokens.num(),
                u.cache_read_input_tokens.num(),
                u.cache_creation_input_tokens.num(),
                w1h,
            ),
        })
    })();
    (reply, true)
}

pub(super) fn claude_reply_from_value(v: &Value) -> Option<ClaudeReply> {
    let m = v.get("message")?;
    let (u, model) = (m.get("usage")?, m.get("model")?.as_str()?);
    if v.get("type")?.as_str()? != "assistant" || model.starts_with('<') {
        return None; // `<synthetic>`: messages Claude Code writes itself, not billed
    }
    let key = format!(
        "{}|{}",
        m.get("id")?.as_str()?,
        v["requestId"].as_str().unwrap_or("")
    );
    let n = |o: &Value, k: &str| o.get(k).and_then(Value::as_u64).unwrap_or(0);
    let w1h = u
        .get("cache_creation")
        .map_or(0, |c| n(c, "ephemeral_1h_input_tokens"));
    Some(ClaudeReply {
        key,
        model: model.into(),
        timestamp: v
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_owned),
        tokens: claude_tokens(
            n(u, "input_tokens"),
            n(u, "output_tokens"),
            n(u, "cache_read_input_tokens"),
            n(u, "cache_creation_input_tokens"),
            w1h,
        ),
    })
}

/// The `Value` reader: slower, reads any shape the typed one declines (a `null` usage, a wrong type, a repeated key).
#[cfg(test)]
pub(super) fn claude_reply_value(line: &[u8]) -> Option<ClaudeReply> {
    let v: Value = serde_json::from_slice(line).ok()?;
    claude_reply_from_value(&v)
}

/// Claude Code: assistant lines carry `message.usage`; one request is written once per content block, so dedupe on ids.
pub(crate) fn claude_line(line: &[u8], st: &mut FileState) -> Option<(String, String, Tokens)> {
    if has(line, b"\"rate_limit_info\"")
        && let Ok(v) = serde_json::from_slice::<Value>(line)
        && let Some(r) = v
            .get("apiErrorParams")
            .and_then(|p| p.get("rate_limit_info"))
            .and_then(Value::as_object)
        && let Some(rate_limit_type) = r.get("rateLimitType").and_then(Value::as_str)
        && let Some(resets_at) = r.get("resetsAt").and_then(Value::as_i64)
        && let Some(seen) = v.get("timestamp").and_then(Value::as_str).and_then(unix)
    {
        // A refused request: Claude Code writes the limit that was hit and when it resets, never the share used before.
        record_claude_meta_value(&v, st);
        let window = match rate_limit_type {
            "five_hour" => "5h",
            "seven_day" => "weekly",
            other => other,
        };
        let l = Limit {
            seen,
            used_percent: 100.0,
            resets_at,
        };
        st.limit("claude-code", window, l);
        return None;
    }
    let has_usage = has(line, b"\"usage\"");
    let has_meta = claude_has_meta(line);
    if !has_usage && !has_meta {
        return None;
    }
    if !has_usage {
        if let Ok(l) = serde_json::from_slice::<ClaudeLine>(line) {
            record_claude_meta_typed(&l, st);
        } else if let Ok(v) = serde_json::from_slice::<Value>(line) {
            record_claude_meta_value(&v, st);
        }
        return None;
    }
    let (typed_reply, parsed) = claude_reply_typed(line, st);
    let reply = match typed_reply {
        Some(r) => r,
        None => {
            let v: Value = serde_json::from_slice(line).ok()?;
            if !parsed && has_meta {
                record_claude_meta_value(&v, st);
            }
            claude_reply_from_value(&v)?
        }
    };
    if st.recent.contains(&reply.key) {
        return None;
    }
    st.recent.push_back(reply.key);
    if st.recent.len() > RECENT {
        st.recent.pop_front();
    }
    let ts = reply.timestamp?;
    Some((
        utc_date(&ts)?,
        reply.model.clone(),
        request(&reply.model, reply.tokens),
    ))
}

#[derive(Deserialize, Default)]
struct GitBranch<'a> {
    #[serde(default, borrow)]
    branch: Lax<'a>,
}

#[derive(Deserialize, Default)]
struct MetaFields<'a> {
    #[serde(default, borrow)]
    cwd: Lax<'a>,
    #[serde(default, borrow)]
    workspace: Lax<'a>,
    #[serde(default, borrow)]
    branch: Lax<'a>,
    #[serde(default, borrow)]
    git_branch: Lax<'a>,
    #[serde(default, borrow, rename = "gitBranch")]
    git_branch_camel: Lax<'a>,
    #[serde(default, borrow)]
    git: GitBranch<'a>,
    #[serde(default, borrow)]
    role: Lax<'a>,
    #[serde(default, borrow)]
    agent_role: Lax<'a>,
    #[serde(default, borrow)]
    label: Lax<'a>,
    #[serde(default, borrow, rename = "agentType")]
    agent_type: Lax<'a>,
    #[serde(default, borrow)]
    labels: Vec<Lax<'a>>,
}

impl MetaFields<'_> {
    fn record(self, st: &mut FileState) {
        if let Some(s) = self.cwd.str() {
            st.meta.set_cwd(&s);
        }
        if let Some(s) = self.workspace.str() {
            st.meta.set_cwd(&s);
        }
        if let Some(s) = self.branch.str() {
            st.meta.set_branch(&s);
        }
        if let Some(s) = self.git_branch.str() {
            st.meta.set_branch(&s);
        }
        if let Some(s) = self.git_branch_camel.str() {
            st.meta.set_branch(&s);
        }
        if let Some(s) = self.git.branch.str() {
            st.meta.set_branch(&s);
        }
        if let Some(s) = self.role.str() {
            st.meta.add_label(&s);
        }
        if let Some(s) = self.agent_role.str() {
            st.meta.add_label(&s);
        }
        if let Some(s) = self.label.str() {
            st.meta.add_label(&s);
        }
        if let Some(s) = self.agent_type.str() {
            st.meta.add_label(&s);
        }
        for item in self.labels {
            if let Some(s) = item.str() {
                st.meta.add_label(&s);
            }
        }
    }
}

pub(super) fn antigravity_has_meta(line: &[u8]) -> bool {
    has(line, b"\"SESSION_META\"")
        || has(line, b"\"METADATA\"")
        || has(line, b"\"CONTEXT\"")
        || has(line, b"\"cwd\"")
        || has(line, b"\"workspace\"")
        || has(line, b"\"branch\"")
        || has(line, b"\"git_branch\"")
        || has(line, b"\"gitBranch\"")
        || has(line, b"\"role\"")
        || has(line, b"\"agent_role\"")
        || has(line, b"\"label\"")
}

#[derive(Deserialize)]
struct AntigravityRaw<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: Lax<'a>,
    #[serde(default, borrow)]
    model: Lax<'a>,
    #[serde(default, borrow)]
    created_at: Lax<'a>,
    #[serde(default)]
    input_tokens: Lax<'a>,
    #[serde(default)]
    cache_read_tokens: Lax<'a>,
    #[serde(default)]
    output_tokens: Lax<'a>,
    #[serde(default, borrow)]
    cwd: Lax<'a>,
    #[serde(default, borrow)]
    workspace: Lax<'a>,
    #[serde(default, borrow)]
    branch: Lax<'a>,
    #[serde(default, borrow)]
    git_branch: Lax<'a>,
    #[serde(default, borrow, rename = "gitBranch")]
    git_branch_camel: Lax<'a>,
    #[serde(default, borrow)]
    git: GitBranch<'a>,
    #[serde(default, borrow)]
    role: Lax<'a>,
    #[serde(default, borrow)]
    agent_role: Lax<'a>,
    #[serde(default, borrow)]
    label: Lax<'a>,
    #[serde(default, borrow, rename = "agentType")]
    agent_type: Lax<'a>,
    #[serde(default, borrow)]
    labels: Vec<Lax<'a>>,
    #[serde(default, borrow)]
    metadata: Option<MetaFields<'a>>,
    #[serde(default, borrow)]
    payload: Option<MetaFields<'a>>,
    #[serde(default, borrow)]
    data: Option<MetaFields<'a>>,
}

/// Antigravity (`agy` CLI / IDE / ACP / T3 Code): each `PLANNER_RESPONSE` line carries `model`, `input_tokens`
/// (uncached input), `cache_read_tokens`, `output_tokens`, and `created_at` (RFC 3339).
pub(crate) fn antigravity_line(
    line: &[u8],
    st: &mut FileState,
) -> Option<(String, String, Tokens)> {
    let is_planner = has(line, b"\"PLANNER_RESPONSE\"");
    let has_meta = antigravity_has_meta(line);
    if !is_planner && !has_meta {
        return None;
    }
    let v: AntigravityRaw<'_> = serde_json::from_slice(line).ok()?;
    let kind = v.kind.str().unwrap_or_default();
    if matches!(kind.as_ref(), "USER_INPUT" | "GENERIC") {
        return None;
    }
    if has_meta {
        MetaFields {
            cwd: v.cwd,
            workspace: v.workspace,
            branch: v.branch,
            git_branch: v.git_branch,
            git_branch_camel: v.git_branch_camel,
            git: v.git,
            role: v.role,
            agent_role: v.agent_role,
            label: v.label,
            agent_type: v.agent_type,
            labels: v.labels,
        }
        .record(st);
        if matches!(kind.as_ref(), "SESSION_META" | "METADATA" | "CONTEXT") {
            if let Some(obj) = v.metadata {
                obj.record(st);
            }
            if let Some(obj) = v.payload {
                obj.record(st);
            }
            if let Some(obj) = v.data {
                obj.record(st);
            }
        }
    }
    if kind != "PLANNER_RESPONSE" {
        return None;
    }
    let (input, cache_read, output) = (
        v.input_tokens.num(),
        v.cache_read_tokens.num(),
        v.output_tokens.num(),
    );
    if input == 0 && cache_read == 0 && output == 0 {
        return None;
    }
    let model = v
        .model
        .str()
        .unwrap_or(std::borrow::Cow::Borrowed("unknown"));
    let t = Tokens {
        input,
        output,
        cache_read,
        ..Default::default()
    };
    Some((
        utc_date(v.created_at.str()?.as_ref())?,
        model.as_ref().into(),
        request(model.as_ref(), t),
    ))
}

pub(super) fn dsh_has_meta(line: &[u8]) -> bool {
    has(line, b"\"session/start\"")
        || has(line, b"\"session/meta\"")
        || has(line, b"\"cwd\"")
        || has(line, b"\"branch\"")
        || has(line, b"\"gitBranch\"")
        || has(line, b"\"role\"")
        || has(line, b"\"label\"")
}

#[derive(Deserialize, Default)]
struct DshUsage<'a> {
    #[serde(default, borrow, rename = "inputTokens")]
    input: Lax<'a>,
    #[serde(default, borrow, rename = "outputTokens")]
    output: Lax<'a>,
    #[serde(default, borrow, rename = "cacheReadTokens")]
    cache_read: Lax<'a>,
    #[serde(default, borrow, rename = "cacheWriteTokens")]
    cache_write: Lax<'a>,
}

#[derive(Deserialize, Default)]
struct DshSource<'a> {
    #[serde(default, borrow)]
    model: Lax<'a>,
}

#[derive(Deserialize, Default)]
struct DshMessage<'a> {
    #[serde(default, borrow)]
    source: DshSource<'a>,
}

#[derive(Deserialize, Default)]
struct DshData<'a> {
    #[serde(default)]
    usage: Option<DshUsage<'a>>,
    #[serde(default, borrow)]
    message: DshMessage<'a>,
    #[serde(default, borrow)]
    cwd: Lax<'a>,
    #[serde(default, borrow)]
    workspace: Lax<'a>,
    #[serde(default, borrow)]
    branch: Lax<'a>,
    #[serde(default, borrow)]
    git_branch: Lax<'a>,
    #[serde(default, borrow, rename = "gitBranch")]
    git_branch_camel: Lax<'a>,
    #[serde(default, borrow)]
    git: GitBranch<'a>,
    #[serde(default, borrow)]
    role: Lax<'a>,
    #[serde(default, borrow)]
    agent_role: Lax<'a>,
    #[serde(default, borrow)]
    label: Lax<'a>,
    #[serde(default, borrow, rename = "agentType")]
    agent_type: Lax<'a>,
    #[serde(default, borrow)]
    labels: Vec<Lax<'a>>,
}

#[derive(Deserialize)]
struct DshRaw<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: Lax<'a>,
    #[serde(default)]
    time: Option<i64>,
    #[serde(default, borrow)]
    data: Option<DshData<'a>>,
    #[serde(default, borrow)]
    cwd: Lax<'a>,
    #[serde(default, borrow)]
    workspace: Lax<'a>,
    #[serde(default, borrow)]
    branch: Lax<'a>,
    #[serde(default, borrow)]
    git_branch: Lax<'a>,
    #[serde(default, borrow, rename = "gitBranch")]
    git_branch_camel: Lax<'a>,
    #[serde(default, borrow)]
    git: GitBranch<'a>,
    #[serde(default, borrow)]
    role: Lax<'a>,
    #[serde(default, borrow)]
    agent_role: Lax<'a>,
    #[serde(default, borrow)]
    label: Lax<'a>,
    #[serde(default, borrow, rename = "agentType")]
    agent_type: Lax<'a>,
    #[serde(default, borrow)]
    labels: Vec<Lax<'a>>,
}

/// DeepSeek Harness: each `assistant/message` line carries its reply's `usage` (input excludes cache reads) and the model in
/// `message.source.model`; `time` is in milliseconds.
pub(crate) fn dsh_line(line: &[u8], st: &mut FileState) -> Option<(String, String, Tokens)> {
    let has_usage = has(line, b"\"usage\"");
    let has_meta = dsh_has_meta(line);
    if !has_usage && !has_meta {
        return None;
    }
    let v: DshRaw<'_> = serde_json::from_slice(line).ok()?;
    let kind = v.kind.str()?;
    if kind == "user/message" {
        return None;
    }
    let (usage, model, data_meta) = if let Some(d) = v.data {
        (
            d.usage,
            d.message.source.model,
            Some(MetaFields {
                cwd: d.cwd,
                workspace: d.workspace,
                branch: d.branch,
                git_branch: d.git_branch,
                git_branch_camel: d.git_branch_camel,
                git: d.git,
                role: d.role,
                agent_role: d.agent_role,
                label: d.label,
                agent_type: d.agent_type,
                labels: d.labels,
            }),
        )
    } else {
        (None, DshSource::default().model, None)
    };
    if has_meta {
        MetaFields {
            cwd: v.cwd,
            workspace: v.workspace,
            branch: v.branch,
            git_branch: v.git_branch,
            git_branch_camel: v.git_branch_camel,
            git: v.git,
            role: v.role,
            agent_role: v.agent_role,
            label: v.label,
            agent_type: v.agent_type,
            labels: v.labels,
        }
        .record(st);
        if matches!(kind.as_ref(), "session/start" | "session/meta")
            && let Some(meta) = data_meta
        {
            meta.record(st);
        }
    }
    if kind != "assistant/message" {
        return None;
    }
    let u = usage?;
    let model = model
        .str()
        .unwrap_or(std::borrow::Cow::Borrowed("deepseek"));
    let t = Tokens {
        input: u.input.num(),
        output: u.output.num(),
        cache_read: u.cache_read.num(),
        cache_write_5m: u.cache_write.num(),
        ..Default::default()
    };
    let date = time::OffsetDateTime::from_unix_timestamp(v.time? / 1000)
        .ok()?
        .date()
        .to_string();
    Some((date, model.as_ref().into(), request(model.as_ref(), t)))
}

#[derive(Deserialize, Default)]
struct CodexThreadSpawn<'a> {
    #[serde(default, borrow)]
    agent_role: Lax<'a>,
    #[serde(default, borrow)]
    role: Lax<'a>,
    #[serde(default, borrow)]
    agent_nickname: Lax<'a>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CodexSubagent<'a> {
    Str(#[serde(borrow)] std::borrow::Cow<'a, str>),
    Bool(bool),
    Obj {
        #[serde(default, borrow)]
        role: Lax<'a>,
        #[serde(default, borrow)]
        agent_role: Lax<'a>,
        #[serde(default, borrow)]
        kind: Lax<'a>,
        #[serde(default, borrow, rename = "type")]
        ty: Lax<'a>,
        #[serde(default, borrow)]
        thread_spawn: Option<CodexThreadSpawn<'a>>,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CodexSource<'a> {
    Str(#[serde(borrow)] std::borrow::Cow<'a, str>),
    Obj {
        #[serde(default, borrow)]
        subagent: Option<CodexSubagent<'a>>,
    },
}

#[derive(Deserialize, Default)]
struct CodexUsage<'a> {
    #[serde(default, borrow)]
    input_tokens: Lax<'a>,
    #[serde(default, borrow)]
    output_tokens: Lax<'a>,
    #[serde(default, borrow)]
    cached_input_tokens: Lax<'a>,
    #[serde(default, borrow)]
    cache_write_input_tokens: Lax<'a>,
}

#[derive(Deserialize, Default)]
struct CodexPayload<'a> {
    #[serde(default, borrow)]
    cwd: Lax<'a>,
    #[serde(default, borrow)]
    model: Lax<'a>,
    #[serde(default, borrow)]
    git: GitBranch<'a>,
    #[serde(default, borrow)]
    source: Option<CodexSource<'a>>,
    #[serde(default, borrow)]
    agent_role: Lax<'a>,
    #[serde(default, borrow)]
    agent_nickname: Lax<'a>,
    #[serde(default)]
    usage: CodexUsage<'a>,
}

#[derive(Deserialize)]
struct CodexRaw<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: Lax<'a>,
    #[serde(default, borrow)]
    timestamp: Lax<'a>,
    #[serde(default, borrow)]
    payload: CodexPayload<'a>,
}

fn record_codex_payload(payload: CodexPayload<'_>, st: &mut FileState) {
    if let Some(s) = payload.cwd.str() {
        st.meta.set_cwd(&s);
    }
    if let Some(s) = payload.git.branch.str() {
        st.meta.set_branch(&s);
    }
    if let Some(src) = payload.source {
        match src {
            CodexSource::Str(s) => st.meta.add_label(&s),
            CodexSource::Obj {
                subagent: Some(sub),
            } => match sub {
                CodexSubagent::Str(s) => {
                    st.meta.add_label("subagent");
                    st.meta.add_label(&s);
                }
                CodexSubagent::Bool(true) => st.meta.add_label("subagent"),
                CodexSubagent::Bool(false) => {}
                CodexSubagent::Obj {
                    role,
                    agent_role,
                    kind,
                    ty,
                    thread_spawn,
                } => {
                    st.meta.add_label("subagent");
                    for f in [role, agent_role, kind, ty] {
                        if let Some(s) = f.str() {
                            st.meta.add_label(&s);
                        }
                    }
                    if let Some(spawn) = thread_spawn {
                        for f in [spawn.agent_role, spawn.role, spawn.agent_nickname] {
                            if let Some(s) = f.str() {
                                st.meta.add_label(&s);
                            }
                        }
                    }
                }
            },
            CodexSource::Obj { subagent: None } => {}
        }
    }
    for f in [payload.agent_role, payload.agent_nickname] {
        if let Some(s) = f.str() {
            st.meta.add_label(&s);
        }
    }
}

/// Codex: `session_meta` sets session metadata; `turn_context` sets the model (and cwd); each `token_usage_record` is one response, input including its cached part.
pub(crate) fn codex_line(line: &[u8], st: &mut FileState) -> Option<(String, String, Tokens)> {
    let (meta, turn, record) = (
        has(line, b"\"session_meta\""),
        has(line, b"\"turn_context\""),
        has(line, b"\"token_usage_record\""),
    );
    if !meta && !turn && !record {
        if has(line, b"\"rate_limits\"") {
            codex_limits(line, st);
        }
        return None;
    }
    let v: CodexRaw<'_> = serde_json::from_slice(line).ok()?;
    let kind = v.kind.str()?;
    if kind == "session_meta" {
        record_codex_payload(v.payload, st);
        return None;
    }
    if kind == "turn_context" {
        if let Some(cwd) = v.payload.cwd.str() {
            st.meta.set_cwd(&cwd);
        }
        if let Some(model) = v.payload.model.str() {
            st.model = model.into_owned();
        }
        return None;
    }
    if kind != "token_usage_record" {
        return None;
    }
    if st.model.is_empty() {
        st.model = "unknown".into(); // a response logged before its turn's settings: counted, not priced
    }
    let u = v.payload.usage;
    let cached = u.cached_input_tokens.num();
    let t = Tokens {
        input: u.input_tokens.num().saturating_sub(cached),
        output: u.output_tokens.num(),
        cache_read: cached,
        cache_write_5m: u.cache_write_input_tokens.num(),
        ..Default::default()
    };
    Some((
        utc_date(v.timestamp.str()?.as_ref())?,
        st.model.clone(),
        request(&st.model, t),
    ))
}

/// Codex writes its limits with every token count: the share used of each window, its length and its reset time.
pub(super) fn codex_limits(line: &[u8], st: &mut FileState) -> Option<()> {
    let v: Value = serde_json::from_slice(line).ok()?;
    let seen = unix(v["timestamp"].as_str()?)?;
    let r = &v["payload"]["rate_limits"];
    for w in [&r["primary"], &r["secondary"]] {
        let (Some(used), Some(minutes), Some(resets_at)) = (
            w["used_percent"].as_f64(),
            w["window_minutes"].as_i64(),
            w["resets_at"].as_i64(),
        ) else {
            continue;
        };
        let window = match minutes {
            300 => "5h".to_string(),
            10080 => "weekly".to_string(),
            m => format!("{m}m"),
        };
        let l = Limit {
            seen,
            used_percent: used,
            resets_at,
        };
        st.limit("codex", &window, l);
    }
    Some(())
}

pub(crate) fn utc_date(ts: &str) -> Option<String> {
    if let Ok(dt) = time::OffsetDateTime::parse(ts, &time::format_description::well_known::Rfc3339)
    {
        return Some(dt.to_offset(time::UtcOffset::UTC).date().to_string());
    }
    ts.get(..10)
        .filter(|d| d.len() == 10 && d.as_bytes()[4] == b'-' && d.as_bytes()[7] == b'-')
        .map(str::to_string)
}

pub(crate) type Parse = fn(&[u8], &mut FileState) -> Option<(String, String, Tokens)>;

#[cfg(test)]
mod w4b_parser_tests {
    use super::*;

    #[test]
    fn parsers_convert_rfc3339_offsets_to_utc_date() {
        let mut st = FileState::default();
        let claude = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-12-18T00:30:00+02:00",
            "message": {
                "id": "m-off-1",
                "model": "claude-sonnet-4-5",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }
        })
        .to_string();
        let (date, _, _) = claude_line(claude.as_bytes(), &mut st).unwrap();
        assert_eq!(date, "2026-12-17");

        let mut agy_st = FileState::default();
        let agy = serde_json::json!({
            "type": "PLANNER_RESPONSE",
            "created_at": "2026-12-18T00:30:00+02:00",
            "model": "gemini-2.5-pro",
            "input_tokens": 10,
            "output_tokens": 5
        })
        .to_string();
        let (agy_date, _, _) = antigravity_line(agy.as_bytes(), &mut agy_st).unwrap();
        assert_eq!(agy_date, "2026-12-17");

        let mut codex_st = FileState::default();
        let codex = serde_json::json!({
            "type": "token_usage_record",
            "timestamp": "2026-12-18T00:30:00+02:00",
            "payload": {
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 5
                }
            }
        })
        .to_string();
        let (codex_date, _, _) = codex_line(codex.as_bytes(), &mut codex_st).unwrap();
        assert_eq!(codex_date, "2026-12-17");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_input_rate_limit_info_keeps_usage_and_real_event_records_limit() {
        let mut st = FileState::default();
        let assistant = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-12-20T12:00:00Z",
            "requestId": "req-rl-1",
            "message": {
                "id": "msg-rl-1",
                "model": "claude-sonnet-4-5",
                "usage": {"input_tokens": 1000, "output_tokens": 200},
                "content": [{"type": "tool_use", "input": {"rate_limit_info": {}}}]
            }
        })
        .to_string();
        let (date, model, tokens) = claude_line(assistant.as_bytes(), &mut st).unwrap();
        assert_eq!(date, "2026-12-20");
        assert_eq!(model, "claude-sonnet-4-5");
        assert_eq!(tokens.input, 1000);
        assert_eq!(tokens.output, 200);
        assert!(tokens.api_price_usd > 0.0);
        assert!(st.limits.is_empty());

        let event = serde_json::json!({
            "type": "system",
            "timestamp": "2026-12-20T12:05:00Z",
            "apiErrorParams": {
                "rate_limit_info": {
                    "rateLimitType": "five_hour",
                    "resetsAt": 1797775200
                }
            }
        })
        .to_string();
        assert!(claude_line(event.as_bytes(), &mut st).is_none());
        let limit = st.limits.get("claude-code|5h").unwrap();
        assert_eq!(limit.used_percent, 100.0);
        assert_eq!(limit.resets_at, 1797775200);
        assert_eq!(limit.seen, unix("2026-12-20T12:05:00Z").unwrap());
    }

    #[test]
    fn incomplete_api_error_rate_limit_info_falls_through_to_usage() {
        let mut st = FileState::default();
        let partial = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-12-20T12:00:00Z",
            "message": {
                "id": "msg-rl-2",
                "model": "claude-sonnet-4-5",
                "usage": {"input_tokens": 50, "output_tokens": 10}
            },
            "apiErrorParams": {
                "rate_limit_info": {
                    "rateLimitType": "five_hour"
                }
            }
        })
        .to_string();
        let (_, _, tokens) = claude_line(partial.as_bytes(), &mut st).unwrap();
        assert_eq!(tokens.input, 50);
        assert_eq!(tokens.output, 10);
        assert!(st.limits.is_empty());
    }
}
