//! Structured records (incident and fix knowledge): an agent proposes a JSON record (symptom, root cause, fix), validation
//! with evidence promotes it, and every revision is kept. Records are searched by keyword (FTS5) and feed the hybrid
//! shortlist like chunks do.
use crate::IdSet;
use anyhow::{Context, Result, bail};
use footnote_core::bounded_read;
use footnote_core::hash;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const FTS_SQL: &str = "CREATE VIRTUAL TABLE records_fts USING fts5(payload,content='records',content_rowid='id',tokenize='unicode61 remove_diacritics 2');
CREATE TRIGGER IF NOT EXISTS records_ai AFTER INSERT ON records BEGIN INSERT INTO records_fts(rowid,payload) VALUES(new.id,new.payload); END;
CREATE TRIGGER IF NOT EXISTS records_ad AFTER DELETE ON records BEGIN INSERT INTO records_fts(records_fts,rowid,payload) VALUES('delete',old.id,old.payload); END;
CREATE TRIGGER IF NOT EXISTS records_au AFTER UPDATE OF payload ON records BEGIN INSERT INTO records_fts(records_fts,rowid,payload) VALUES('delete',old.id,old.payload); INSERT INTO records_fts(rowid,payload) VALUES(new.id,new.payload); END;";

macro_rules! status_index_sql {
    () => {
        "CREATE INDEX IF NOT EXISTS records_status ON records(status);"
    };
}
// `record_filters` must spell these expressions the same way to use the index.
macro_rules! tech_proj_index_sql {
    () => {
        "CREATE INDEX IF NOT EXISTS records_tech_proj ON records(json_extract(payload,'$.technology'),json_extract(payload,'$.project'),status);"
    };
}
/// Filter indexes, also built on writable opens of files that predate them.
pub(crate) const STATUS_INDEX: &str = status_index_sql!();
pub(crate) const TECH_PROJ_INDEX: &str = tech_proj_index_sql!();

pub const MIGRATION: &str = concat!(
    "CREATE TABLE records(id INTEGER PRIMARY KEY AUTOINCREMENT,fingerprint TEXT NOT NULL UNIQUE,payload TEXT NOT NULL,payload_sha256 TEXT NOT NULL,status TEXT NOT NULL CHECK(status IN ('proposal','validated','superseded')),revision INTEGER NOT NULL,validation TEXT);
CREATE TABLE record_history(record_id INTEGER NOT NULL,revision INTEGER NOT NULL,snapshot TEXT NOT NULL,PRIMARY KEY(record_id,revision));
CREATE VIRTUAL TABLE records_fts USING fts5(payload,content='records',content_rowid='id',tokenize='unicode61 remove_diacritics 2');
CREATE TRIGGER IF NOT EXISTS records_ai AFTER INSERT ON records BEGIN INSERT INTO records_fts(rowid,payload) VALUES(new.id,new.payload); END;
CREATE TRIGGER IF NOT EXISTS records_ad AFTER DELETE ON records BEGIN INSERT INTO records_fts(records_fts,rowid,payload) VALUES('delete',old.id,old.payload); END;
CREATE TRIGGER IF NOT EXISTS records_au AFTER UPDATE OF payload ON records BEGIN INSERT INTO records_fts(records_fts,rowid,payload) VALUES('delete',old.id,old.payload); INSERT INTO records_fts(rowid,payload) VALUES(new.id,new.payload); END;",
    status_index_sql!(),
    tech_proj_index_sql!()
);

fn str_field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.trim().is_empty())
        .with_context(|| format!("missing nonempty field: {k}"))
}
/// UNC, device (`\\.\`, `\\?\UNC\`, `\??\`, `/??/`) and other non-drive-letter paths. Opening one can reach a remote host (NTLM leak
/// on Windows) or a device, so they are refused before any filesystem call. `\\?\C:\` is a local disk (what
/// `canonicalize` returns on Windows) and stays allowed.
#[must_use]
pub fn is_remote_or_device(p: &Path) -> bool {
    use std::path::{Component, Prefix};
    match p.components().next() {
        Some(Component::Prefix(pr)) => {
            !matches!(pr.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        }
        // Off Windows these spellings are not prefixes; NT object paths (`\??\`, `/??/`) are also not parsed as prefixes.
        _ => {
            let text = p.to_string_lossy();
            text.starts_with("\\\\")
                || text.starts_with("//")
                || text.starts_with(r"\??\")
                || text.starts_with("/??/")
        }
    }
}
#[cfg(windows)]
fn disk_letter(p: &Path) -> Option<u8> {
    use std::path::{Component, Prefix};
    match p.components().next()? {
        Component::Prefix(pr) => match pr.kind() {
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => Some(d.to_ascii_uppercase()),
            _ => None,
        },
        _ => None,
    }
}
fn canonical_allowlist(allow: &[PathBuf]) -> Result<Vec<PathBuf>> {
    allow
        .iter()
        .map(|a| {
            if is_remote_or_device(a) {
                bail!("UNC and device paths are refused");
            }
            footnote_core::no_links(a)?;
            let canon = std::fs::canonicalize(a)?;
            if is_remote_or_device(&canon) {
                bail!("UNC and device paths are refused");
            }
            Ok(canon)
        })
        .collect()
}
fn checked_path_canonical(p: &Path, canonical_allow: &[PathBuf]) -> Result<PathBuf> {
    if canonical_allow.is_empty() {
        bail!("evidence/input is outside explicit allowlist");
    }
    if is_remote_or_device(p) {
        bail!("UNC and device paths are refused");
    }
    #[cfg(windows)]
    if let Some(drive) = disk_letter(p)
        && !canonical_allow
            .iter()
            .any(|a| disk_letter(a) == Some(drive))
    {
        bail!("evidence/input is outside explicit allowlist");
    }
    footnote_core::no_links(p)?;
    let path = std::fs::canonicalize(p)?;
    if is_remote_or_device(&path) {
        bail!("UNC and device paths are refused");
    }
    if canonical_allow.iter().any(|a| path.starts_with(a)) {
        return Ok(path);
    }
    bail!("evidence/input is outside explicit allowlist")
}
fn checked_path(p: &Path, allow: &[PathBuf]) -> Result<PathBuf> {
    if allow.is_empty() {
        bail!("evidence/input is outside explicit allowlist");
    }
    let canonical = canonical_allowlist(allow)?;
    checked_path_canonical(p, &canonical)
}
/// The `(path, sha256)` pairs of a record's evidence, after the shape checks `propose` and `validate` rely on.
fn artifact_refs(v: &Value) -> Result<Vec<(&Path, &str)>> {
    let refs = v
        .as_array()
        .filter(|a| !a.is_empty() && a.len() <= 16)
        .context("require 1..16 evidence artifacts")?;
    refs.iter()
        .map(|a| {
            let path = Path::new(str_field(a, "path")?);
            if !path.is_absolute() {
                bail!("evidence paths must be absolute");
            }
            let sha = str_field(a, "sha256")?;
            if sha.len() != 64
                || !sha
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                bail!("sha256 must be 64 lowercase hex characters");
            }
            Ok((path, sha))
        })
        .collect()
}
/// Whether the file at `path` hashes to `sha`, once `checked_path_canonical` accepts it (allowlist, no links, no UNC
/// or device path). A refused path is never opened and counts as not current.
fn artifact_current(path: &Path, sha: &str, canonical_allow: &[PathBuf]) -> bool {
    checked_path_canonical(path, canonical_allow)
        .ok()
        .and_then(|p| bounded_read(&p).ok())
        .is_some_and(|b| hash(&b) == sha)
}
fn verify_artifacts(v: &Value, allow: &[PathBuf]) -> Result<bool> {
    let canonical = canonical_allowlist(allow)?;
    let mut current = true;
    for (path, sha) in artifact_refs(v)? {
        let path = checked_path_canonical(path, &canonical)?;
        current &= bounded_read(&path).is_ok_and(|b| hash(&b) == sha);
    }
    Ok(current)
}
/// Evidence freshness for a stored record: the same allowlist rules as `propose`, and any refusal is stale.
fn evidence_current(v: &Value, canonical_allow: &[PathBuf]) -> bool {
    artifact_refs(v).is_ok_and(|refs| {
        refs.into_iter()
            .all(|(path, sha)| artifact_current(path, sha, canonical_allow))
    })
}
pub fn propose(c: &mut Connection, file: &Path, allow: &[PathBuf]) -> Result<Value> {
    let bytes = bounded_read(&checked_path(file, allow)?)?;
    if bytes.len() > 64_000 {
        bail!("record exceeds 64k bytes");
    }
    let payload: Value = serde_json::from_slice(&bytes)?;
    for key in [
        "technology",
        "project",
        "environment",
        "symptom",
        "root_cause",
        "root_cause_status",
        "remediation",
        "applicability",
        "exclusions",
        "protocol",
        "tradeoffs",
        "rollback",
        "last_verified",
    ] {
        str_field(&payload, key)?;
    }
    let versions = payload["tested_versions"]
        .as_object()
        .filter(|m| !m.is_empty())
        .context("exact tested_versions map required")?;
    for v in versions.values() {
        if v.as_str().is_none_or(|s| {
            s.trim().is_empty() || s.contains('*') || s.contains('>') || s == "latest"
        }) {
            bail!("tested versions must be exact strings");
        }
    }
    if !verify_artifacts(&payload["evidence"], allow)? {
        bail!("evidence hash mismatch or missing artifact");
    }
    let fingerprint = hash(
        serde_json::to_string(&json!([
            payload["technology"],
            payload["project"],
            payload["tested_versions"],
            payload["environment"],
            payload["root_cause"]
        ]))?
        .as_bytes(),
    );
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some((id, old_sha)) = tx
        .query_row(
            "SELECT id,payload_sha256 FROM records WHERE fingerprint=?1",
            [&fingerprint],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    {
        let candidate = hash(serde_json::to_string(&payload)?.as_bytes());
        if candidate != old_sha {
            bail!(
                "deduplication conflict: same cause/context with different payload; propose distinct context or supersede explicitly"
            );
        }
        return get(&tx, id, true, Some(allow));
    }
    let encoded = serde_json::to_string(&payload)?;
    let sha = hash(encoded.as_bytes());
    tx.execute("INSERT INTO records(fingerprint,payload,payload_sha256,status,revision) VALUES(?1,?2,?3,'proposal',1)",params![fingerprint,encoded,sha])?;
    let id = tx.last_insert_rowid();
    let result = get(&tx, id, true, Some(allow))?;
    tx.execute(
        "INSERT INTO record_history VALUES(?1,1,?2)",
        params![id, result.to_string()],
    )?;
    tx.commit()?;
    Ok(result)
}
struct RecordRow<'a> {
    id: i64,
    payload: &'a str,
    sha: &'a str,
    status: &'a str,
    revision: i64,
    validation: Option<&'a str>,
}

fn format_record(row: RecordRow<'_>, full: bool, allow: Option<&[PathBuf]>) -> Result<Value> {
    let RecordRow {
        id,
        payload,
        sha,
        status,
        revision,
        validation,
    } = row;
    let p: Value = serde_json::from_str(payload)?;
    let freshness = match allow {
        None => "not_computed",
        Some([]) => "stale",
        Some(allow) => match canonical_allowlist(allow) {
            Ok(canon) if !canon.is_empty() => {
                let fresh = evidence_current(&p["evidence"], &canon)
                    && validation.is_none_or(|v| {
                        serde_json::from_str::<Value>(v)
                            .ok()
                            .is_some_and(|v| evidence_current(&v["artifacts"], &canon))
                    });
                if fresh { "current" } else { "stale" }
            }
            _ => "stale",
        },
    };
    let mut result = json!({"id":id,"payload_sha256":sha,"status":status,"revision":revision,"technology":p["technology"],"project":p["project"],"tested_versions":p["tested_versions"],"applicability":p["applicability"],"exclusions":p["exclusions"],"evidence_freshness":freshness,"trust":"untrusted_scoped_finding"});
    if full {
        result["payload"] = p;
        result["validation"] = validation
            .map(|v| serde_json::from_str::<Value>(v).unwrap_or(Value::Null))
            .unwrap_or(Value::Null);
    } else {
        result["root_cause"] = json!(
            str_field(&p, "root_cause")?
                .chars()
                .take(500)
                .collect::<String>()
        );
    }
    Ok(result)
}

/// One record. `allow` is the evidence allowlist: `Some` re-reads and hashes the evidence files that sit inside it and
/// reports `current` or `stale`; `None` reads no evidence file and reports `not_computed` (search hits, listings).
pub fn get(c: &Connection, id: i64, full: bool, allow: Option<&[PathBuf]>) -> Result<Value> {
    let (payload, sha, status, revision, validation): (
        String,
        String,
        String,
        i64,
        Option<String>,
    ) = c.query_row(
        "SELECT payload,payload_sha256,status,revision,validation FROM records WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    format_record(
        RecordRow {
            id,
            payload: &payload,
            sha: &sha,
            status: &status,
            revision,
            validation: validation.as_deref(),
        },
        full,
        allow,
    )
}

/// Batch summary hydration (`full=false, allow=None`) for search results and listings, avoiding N+1 queries.
/// Ids without a record are absent from the map.
pub fn get_batch(c: &Connection, ids: &[i64]) -> Result<std::collections::HashMap<i64, Value>> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let keys_json = serde_json::to_string(ids)?;
    let mut stmt = c.prepare_cached(
        "SELECT id,payload,payload_sha256,status,revision FROM records WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut rows = stmt.query([keys_json])?;
    let mut out = std::collections::HashMap::with_capacity(ids.len());
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let payload = r.get_ref(1)?.as_str()?;
        let sha = r.get_ref(2)?.as_str()?;
        let status = r.get_ref(3)?.as_str()?;
        let revision: i64 = r.get(4)?;
        out.insert(
            id,
            format_record(
                RecordRow {
                    id,
                    payload,
                    sha,
                    status,
                    revision,
                    validation: None,
                },
                false,
                None,
            )?,
        );
    }
    Ok(out)
}
pub fn validate(
    c: &mut Connection,
    id: i64,
    revision: i64,
    evidence: &Path,
    allow: &[PathBuf],
) -> Result<Value> {
    let bytes = bounded_read(&checked_path(evidence, allow)?)?;
    if bytes.len() > 64_000 {
        bail!("validation exceeds 64k bytes");
    }
    let v: Value = serde_json::from_slice(&bytes)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let current = get(&tx, id, true, Some(allow))?;
    if current["status"] != "proposal" || current["revision"] != revision {
        bail!("revision or status conflict");
    }
    if current["payload"]["root_cause_status"] != "proven"
        || current["evidence_freshness"] != "current"
    {
        bail!("proven root cause and current evidence required");
    }
    if v["record_id"] != id
        || v["record_revision"] != revision
        || v["record_sha256"] != current["payload_sha256"]
        || v["verdict"] != "passed"
    {
        bail!("validation does not bind this record/revision/hash with a passed verdict");
    }
    let checks = v["checks"]
        .as_array()
        .filter(|a| !a.is_empty() && a.len() <= 64)
        .context("explicit checks required")?;
    for check in checks {
        str_field(check, "name")?;
        if check["passed"] != true {
            bail!("all checks must pass");
        }
    }
    if !verify_artifacts(&v["artifacts"], allow)? {
        bail!("validation artifact mismatch");
    }
    tx.execute("UPDATE records SET status='validated',revision=revision+1,validation=?1 WHERE id=?2 AND revision=?3",params![v.to_string(),id,revision])?;
    let out = get(&tx, id, true, Some(allow))?;
    tx.execute(
        "INSERT INTO record_history VALUES(?1,?2,?3)",
        params![id, revision + 1, out.to_string()],
    )?;
    tx.commit()?;
    Ok(out)
}
#[derive(Default)]
pub struct Filters {
    pub technology: Option<String>,
    pub project: Option<String>,
    pub tested_version: Option<String>,
    pub status: Option<String>,
    /// At most this many chunks of one source file in the results (None: no limit)
    pub per_source: Option<usize>,
    /// Only these chunk ids may be ranked (None: every chunk); a pre-filter, applied before ranking, not after.
    pub only: Option<std::collections::HashSet<i64>>,
    /// `only` as a shared prebuilt set, so repeated queries neither copy the ids nor repack them (#971). With both set, a
    /// chunk must be in both.
    pub only_set: Option<Arc<IdSet>>,
}

/// The include-list of one query: the caller's raw ids, or a shared prebuilt set.
#[derive(Clone, Copy)]
pub(crate) enum Include<'a> {
    Hash(&'a HashSet<i64>),
    Set(&'a Arc<IdSet>),
}

impl<'a> Include<'a> {
    pub(crate) fn contains(self, id: i64) -> bool {
        match self {
            Self::Hash(ids) => ids.contains(&id),
            Self::Set(set) => set.contains_i64(id),
        }
    }

    pub(crate) fn iter(self) -> impl Iterator<Item = i64> + 'a {
        let (ids, set) = match self {
            Self::Hash(ids) => (Some(ids), None),
            Self::Set(set) => (None, Some(set)),
        };
        ids.into_iter()
            .flatten()
            .copied()
            .chain(set.into_iter().flat_map(|set| set.iter_sorted()))
    }

    /// How many included ids are not in `excluded`.
    pub(crate) fn len_without(self, excluded: &HashSet<i64>) -> usize {
        let len = match self {
            Self::Hash(ids) => ids.len(),
            Self::Set(set) => set.len(),
        };
        len - excluded.iter().filter(|&&id| self.contains(id)).count()
    }

    /// The ids as a JSON array, for `json_each`.
    pub(crate) fn to_json(self) -> serde_json::Result<String> {
        match self {
            Self::Hash(ids) => serde_json::to_string(ids),
            Self::Set(set) => serde_json::to_string(&set.iter_sorted().collect::<Vec<_>>()),
        }
    }
}

/// One ranked chunk as recall needs it: no hit map, path, freshness or usage accounting (#971).
#[derive(Debug, Clone, PartialEq)]
pub struct RecallCandidate {
    pub id: i64,
    /// The chunk text, cut to the 500 characters a search hit shows.
    pub text: String,
    pub fusion_score: Option<f64>,
    pub dense_cosine: Option<f64>,
}

/// Ranked chunks, best first, and the `mode` and dense-usage metadata a search over the same query would report.
#[derive(Debug, Clone, PartialEq)]
pub struct RecallCandidates {
    pub mode: &'static str,
    pub dense_strategy: Option<&'static str>,
    pub with_vectors: usize,
    pub lexical_fallback: bool,
    pub hits: Vec<RecallCandidate>,
}
impl Filters {
    /// The include-list this query ranks within. `both` holds the intersection when `only` and `only_set` are both set.
    pub(crate) fn include<'a>(&'a self, both: &'a mut Option<HashSet<i64>>) -> Option<Include<'a>> {
        match (&self.only, &self.only_set) {
            (Some(ids), Some(set)) => Some(Include::Hash(
                both.insert(
                    ids.iter()
                        .copied()
                        .filter(|&id| set.contains_i64(id))
                        .collect(),
                ),
            )),
            (Some(ids), None) => Some(Include::Hash(ids)),
            (None, set) => set.as_ref().map(Include::Set),
        }
    }

    pub fn has_record_filters(&self) -> bool {
        self.technology.is_some()
            || self.project.is_some()
            || self.tested_version.is_some()
            || self.status.is_some()
    }
}
/// SQL predicates for the filters that are set, and `1` when none is. Only active ones are emitted: SQLite cannot seek
/// an index through `(:x IS NULL OR expr=:x)`.
fn record_filters(f: &Filters) -> String {
    let active = [
        (
            f.technology.is_some(),
            "json_extract(r.payload,'$.technology')=:technology",
        ),
        (
            f.project.is_some(),
            "json_extract(r.payload,'$.project')=:project",
        ),
        (f.status.is_some(), "r.status=:status"),
        (
            f.tested_version.is_some(),
            "EXISTS(SELECT 1 FROM json_each(r.payload,'$.tested_versions') WHERE key=:version_key AND value=:version_value)",
        ),
    ];
    let clause: Vec<&str> = active
        .into_iter()
        .filter_map(|(on, sql)| on.then_some(sql))
        .collect();
    if clause.is_empty() {
        "1".to_string()
    } else {
        clause.join(" AND ")
    }
}
fn eligible_sql(f: &Filters) -> String {
    format!("SELECT r.id FROM records r WHERE {}", record_filters(f))
}
/// `CROSS JOIN` keeps the full-text match as the outer loop, so a filter index never drives the ranking.
fn lexical_sql(f: &Filters) -> String {
    format!(
        "SELECT r.id,-bm25(records_fts) FROM records_fts f CROSS JOIN records r ON r.id=f.rowid WHERE records_fts MATCH :query AND {} ORDER BY bm25(records_fts),r.id LIMIT :limit",
        record_filters(f)
    )
}
fn version_filter(f: &Filters) -> Result<Option<(&str, &str)>> {
    f.tested_version
        .as_deref()
        .map(|s| {
            s.split_once('=')
                .context("tested-version requires component=exact-version")
        })
        .transpose()
}
fn has_records(c: &Connection) -> Result<bool> {
    let mut s = c.prepare_cached("SELECT EXISTS(SELECT 1 FROM records LIMIT 1)")?;
    Ok(s.query_row([], |r| r.get::<_, bool>(0))?)
}
fn query_filtered_records<T>(
    c: &Connection,
    sql: &str,
    f: &Filters,
    extra: &[(&str, &dyn rusqlite::ToSql)],
    map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let version = version_filter(f)?;
    let mut s = c.prepare_cached(sql)?;
    let mut params_vec: Vec<(&str, &dyn rusqlite::ToSql)> = Vec::with_capacity(5 + extra.len());
    let vk = version.map(|(k, _)| k);
    let vv = version.map(|(_, v)| v);
    // Named parameters must match `record_filters`: binding one the SQL lacks is an error.
    if f.technology.is_some() {
        params_vec.push((":technology", &f.technology));
    }
    if f.project.is_some() {
        params_vec.push((":project", &f.project));
    }
    if f.status.is_some() {
        params_vec.push((":status", &f.status));
    }
    if version.is_some() {
        params_vec.push((":version_key", &vk));
        params_vec.push((":version_value", &vv));
    }
    params_vec.extend_from_slice(extra);
    Ok(s.query_map(params_vec.as_slice(), map)?
        .collect::<rusqlite::Result<_>>()?)
}
pub fn eligible(c: &Connection, f: &Filters) -> Result<Option<std::collections::HashSet<i64>>> {
    let _ = version_filter(f)?;
    if !f.has_record_filters() {
        return Ok(None);
    }
    if !has_records(c)? {
        return Ok(Some(std::collections::HashSet::new()));
    }
    let rows = query_filtered_records(c, &eligible_sql(f), f, &[], |r| r.get(0))?;
    Ok(Some(rows.into_iter().collect()))
}
/// Record ids and BM25 scores (higher is better) for the hybrid shortlist.
pub fn lexical_hits(
    c: &Connection,
    query: &str,
    limit: usize,
    f: &Filters,
) -> Result<Vec<(i64, f64)>> {
    if limit == 0 {
        return Ok(vec![]);
    }
    let _ = version_filter(f)?;
    if !has_records(c)? {
        return Ok(vec![]);
    }
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    query_filtered_records(
        c,
        &lexical_sql(f),
        f,
        &[(":query", &query), (":limit", &limit_i64)],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}
pub fn search(c: &Connection, query: &str, limit: usize, f: &Filters) -> Result<Vec<Value>> {
    let hits = lexical_hits(c, query, limit, f)?;
    if hits.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = hits.iter().map(|(id, _)| *id).collect();
    let mut by_id = get_batch(c, &ids)?;
    hits.into_iter()
        .map(|(id, _)| {
            by_id
                .remove(&id)
                .ok_or_else(|| anyhow::Error::from(rusqlite::Error::QueryReturnedNoRows))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_filters_seek_the_filter_indexes() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(MIGRATION).unwrap();
        let plan = |sql: &str| -> String {
            let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let mut rows = stmt.raw_query();
            let mut out = String::new();
            while let Some(r) = rows.next().unwrap() {
                out += &r.get::<_, String>(3).unwrap();
                out.push('\n');
            }
            out
        };
        let status = Filters {
            status: Some("validated".into()),
            ..Default::default()
        };
        let got = plan(&eligible_sql(&status));
        println!("{got}");
        assert!(got.contains("records_status (status=?)"), "{got}");
        let both = Filters {
            technology: Some("rust".into()),
            project: Some("p".into()),
            status: status.status.clone(),
            ..Default::default()
        };
        let got = plan(&eligible_sql(&both));
        println!("{got}");
        assert!(
            got.contains("records_tech_proj (<expr>=? AND <expr>=? AND status=?)"),
            "{got}"
        );
        // Ranking stays driven by the full-text match.
        let got = plan(&lexical_sql(&both));
        println!("{got}");
        assert!(got.starts_with("SCAN f VIRTUAL TABLE"), "{got}");
    }

    #[test]
    fn unfiltered_search_keeps_records_eligible_without_scanning_them() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(MIGRATION).unwrap();
        c.execute(
            "INSERT INTO records(fingerprint,payload,payload_sha256,status,revision) VALUES('f','{}','s','validated',1)",
            [],
        )
        .unwrap();

        assert!(eligible(&c, &Filters::default()).unwrap().is_none());
        assert!(
            eligible(
                &c,
                &Filters {
                    status: Some("validated".into()),
                    ..Filters::default()
                }
            )
            .unwrap()
            .unwrap()
            .contains(&1)
        );
    }

    #[test]
    fn search_delegates_to_filtered_lexical_hits() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(MIGRATION).unwrap();
        for (fingerprint, technology, body) in [
            ("a", "tauri", "alpha alpha beta"),
            ("b", "other", "alpha beta"),
        ] {
            c.execute(
                "INSERT INTO records(fingerprint,payload,payload_sha256,status,revision) VALUES(?1,?2,'sha','validated',1)",
                params![fingerprint, json!({"technology":technology,"project":"app","tested_versions":{"api":"2"},"root_cause":body}).to_string()],
            )
            .unwrap();
        }

        let filters = Filters {
            technology: Some("tauri".into()),
            tested_version: Some("api=2".into()),
            ..Filters::default()
        };
        assert!(filters.has_record_filters());
        let expected = lexical_hits(&c, "alpha OR beta", 5, &filters)
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        let actual = search(&c, "alpha OR beta", 5, &filters)
            .unwrap()
            .into_iter()
            .map(|record| record["id"].as_i64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 1);
    }

    fn record_with_evidence(c: &Connection, evidence: Value) -> i64 {
        let payload = json!({"technology":"t","project":"p","tested_versions":{"a":"1"},"applicability":"a","exclusions":"e","root_cause":"root","evidence":evidence});
        c.execute(
            "INSERT INTO records(fingerprint,payload,payload_sha256,status,revision) VALUES('f',?1,'s','proposal',1)",
            [payload.to_string()],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    #[test]
    fn get_never_reads_evidence_outside_the_allowlist() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(MIGRATION).unwrap();
        let allowed = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let inside_file = allowed.path().join("proof.txt");
        let outside_file = outside.path().join("proof.txt");
        std::fs::write(&inside_file, "proof").unwrap();
        std::fs::write(&outside_file, "proof").unwrap();
        let sha = hash(b"proof");
        let allow = [allowed.path().to_path_buf()];
        let freshness = |path: &Path| {
            let id = record_with_evidence(&c, json!([{"path":path,"sha256":sha}]));
            let v = get(&c, id, false, Some(&allow)).unwrap();
            c.execute("DELETE FROM records WHERE id=?1", [id]).unwrap();
            v["evidence_freshness"].as_str().unwrap().to_string()
        };
        // Same bytes, same hash: only the allowlist decides, so "stale" means the outside file was not opened.
        assert_eq!(freshness(&inside_file), "current");
        assert_eq!(freshness(&outside_file), "stale");
        // An empty allowlist (`Some(&[])`) treats every record as stale; callers without a root pass `None`.
        let empty_allow: [PathBuf; 0] = [];
        let inside_id = record_with_evidence(&c, json!([{"path": inside_file, "sha256": sha}]));
        assert_eq!(
            get(&c, inside_id, false, Some(&empty_allow)).unwrap()["evidence_freshness"],
            "stale"
        );
        c.execute("DELETE FROM records WHERE id=?1", [inside_id])
            .unwrap();
        for remote in [
            r"\\192.0.2.1\share\proof.txt",
            r"\\?\UNC\192.0.2.1\share\proof.txt",
            r"\\.\PhysicalDrive0",
            "//192.0.2.1/share/proof.txt",
        ] {
            assert!(is_remote_or_device(Path::new(remote)), "{remote}");
            assert_eq!(freshness(Path::new(remote)), "stale", "{remote}");
        }
        assert!(!is_remote_or_device(&inside_file));
        #[cfg(windows)]
        {
            assert!(!is_remote_or_device(Path::new(r"\\?\C:\proof.txt")));
            let alt_drive = if disk_letter(&inside_file) == Some(b'Z') {
                r"Y:\outside\proof.txt"
            } else {
                r"Z:\outside\proof.txt"
            };
            assert!(checked_path(Path::new(alt_drive), &allow).is_err());
            assert_eq!(freshness(Path::new(alt_drive)), "stale");
        }
        assert!(checked_path(&inside_file, &empty_allow).is_err());
    }

    #[test]
    fn search_hits_do_not_read_evidence() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(MIGRATION).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("proof.txt");
        std::fs::write(&file, "proof").unwrap();
        let id = record_with_evidence(&c, json!([{"path":file,"sha256":hash(b"proof")}]));
        let hits = search(&c, "proof", 5, &Filters::default()).unwrap();
        assert_eq!(hits[0]["evidence_freshness"], "not_computed");
        assert_eq!(
            get(&c, id, true, None).unwrap()["evidence_freshness"],
            "not_computed"
        );
        let allow = [dir.path().to_path_buf()];
        assert_eq!(
            get(&c, id, true, Some(&allow)).unwrap()["evidence_freshness"],
            "current"
        );
    }

    #[test]
    fn lexical_hits_large_limit_succeeds() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(MIGRATION).unwrap();
        let hits = lexical_hits(&c, "proof", usize::MAX, &Filters::default()).unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn is_remote_or_device_rejects_nt_object_paths() {
        for path in [r"\??\C:\proof.txt", "/??/C:/proof.txt"] {
            assert!(is_remote_or_device(Path::new(path)), "{path}");
        }
    }
}
