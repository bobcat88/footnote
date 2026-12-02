//! Moving memories between scopes, and browsing.

use super::{
    Connection, Context, LIVE, MEMORY_SCOPE, OptionalExtension, PREFIX, PUBLIC_MEMORY, Result,
    Value, bail, hash, json, normalize_scope, origins_for_ids, params, row, tags_for_ids,
};

struct RescopeRow {
    source_id: i64,
    chunk_id: i64,
    kind: String,
    scope: String,
    observed: String,
    text: String,
    status: String,
}

fn move_memory_scope(tx: &rusqlite::Transaction<'_>, row: &RescopeRow, to: &str) -> Result<bool> {
    let path = format!(
        "{PREFIX}{}",
        &hash(format!("{to}\n{}\n{}", row.kind, row.text).as_bytes())[..32]
    );
    let taken: Option<i64> = tx
        .query_row("SELECT id FROM sources WHERE path=?1", [&path], |r| {
            r.get(0)
        })
        .optional()?;
    if taken.is_some() {
        return Ok(false);
    }
    let heading = format!("{} · {to} · {}", row.kind, row.observed);
    tx.execute(
        "UPDATE sources SET root=?2, path=?3, revision=revision+1 WHERE id=?1",
        params![row.source_id, format!("{PREFIX}{to}"), path],
    )?;
    tx.execute(
        "UPDATE memories SET scope=?2 WHERE source_id=?1",
        params![row.source_id, to],
    )?;
    tx.execute(
        "UPDATE chunks SET heading=?2 WHERE id=?1",
        params![row.chunk_id, heading],
    )?;
    if row.status == "indexed" {
        tx.execute("DELETE FROM search_fts WHERE rowid=?1", [row.chunk_id])?;
        tx.execute(
            "INSERT INTO search_fts(rowid,text,heading) VALUES(?1,?2,?3)",
            params![row.chunk_id, row.text, heading],
        )?;
    }
    Ok(true)
}

/// Move every memory of one project scope to another name (a renamed project, or the switch from folder names to repository
/// names). One transaction; the duplicate-detection path follows the new scope. A memory whose twin already lives under the
/// new name is left where it is and reported.
pub fn rescope(c: &mut Connection, from: &str, to: &str) -> Result<Value> {
    let to = normalize_scope(to);
    if to.trim().is_empty() || to.len() > 200 || normalize_scope(from) == to {
        bail!("give two different scopes of at most 200 bytes");
    }
    anyhow::ensure!(
        normalize_scope(from) != "personal" && to != "personal",
        "project renames cannot move memories across the personal scope boundary"
    );
    let tx = c.transaction()?;
    let rows: Vec<RescopeRow> = {
        let mut s = tx.prepare(
            "SELECT s.id, c.id, m.kind, m.scope, m.observed_at, c.text, s.status FROM memories m JOIN sources s ON s.id=m.source_id JOIN chunks c ON c.source_id=s.id WHERE m.scope=?1",
        )?;
        s.query_map([from], |r| {
            Ok(RescopeRow {
                source_id: r.get(0)?,
                chunk_id: r.get(1)?,
                kind: r.get(2)?,
                scope: r.get(3)?,
                observed: r.get(4)?,
                text: r.get(5)?,
                status: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let (mut moved, mut kept) = (0, Vec::new());
    for row in &rows {
        if move_memory_scope(&tx, row, &to)? {
            moved += 1;
        } else {
            kept.push(row.source_id);
        }
    }
    tx.commit()?;
    Ok(json!({"from": from, "to": to, "moved": moved, "kept_duplicates": kept}))
}

/// Move specific memories (by chunk id, as shown by `memory-list`) to scope `to`. Reversible by calling again with the previous scope.
pub fn rescope_ids(c: &mut Connection, ids: &[i64], to: &str) -> Result<Value> {
    let to = normalize_scope(to);
    if ids.is_empty() {
        bail!("give at least one memory id");
    }
    if to.trim().is_empty() || to.len() > 200 {
        bail!("scope must be 1 to 200 bytes");
    }
    anyhow::ensure!(
        to != "personal",
        "rescope cannot move memories across the personal scope boundary"
    );
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (mut moved, mut unchanged, mut kept) = (Vec::new(), Vec::new(), Vec::new());
    for &chunk_id in ids {
        let row = tx
            .query_row(
                "SELECT s.id, c.id, m.kind, m.scope, m.observed_at, c.text, s.status
                 FROM chunks c JOIN sources s ON s.id=c.source_id JOIN memories m ON m.source_id=s.id
                 WHERE c.id=?1",
                [chunk_id],
                |r| {
                    Ok(RescopeRow {
                        source_id: r.get(0)?,
                        chunk_id: r.get(1)?,
                        kind: r.get(2)?,
                        scope: r.get(3)?,
                        observed: r.get(4)?,
                        text: r.get(5)?,
                        status: r.get(6)?,
                    })
                },
            )
            .optional()?
            .with_context(|| format!("no agent memory with id {chunk_id}"))?;
        anyhow::ensure!(
            normalize_scope(&row.scope) != "personal",
            "rescope cannot move memories across the personal scope boundary"
        );
        if normalize_scope(&row.scope) == to {
            unchanged.push(chunk_id);
            continue;
        }
        if move_memory_scope(&tx, &row, &to)? {
            moved.push(json!({"id": chunk_id, "from": row.scope, "to": to}));
        } else {
            kept.push(chunk_id);
        }
    }
    tx.commit()?;
    Ok(
        json!({"to": to, "moved": moved.len(), "items": moved, "unchanged": unchanged, "kept_duplicates": kept}),
    )
}

/// Live memories, newest first, for browsing: optionally one scope and one kind; paged. Ids are those `forget` takes.
pub fn list(
    c: &Connection,
    scope: Option<&str>,
    kind: Option<&str>,
    limit: usize,
    offset: usize,
) -> Result<Value> {
    if !(1..=200).contains(&limit) {
        bail!("limit must be between 1 and 200");
    }
    let scope = scope.map(normalize_scope);
    let visible = if scope.as_deref() == Some("personal") {
        format!("NOT ({PUBLIC_MEMORY})")
    } else {
        PUBLIC_MEMORY.to_string()
    };
    let filter = format!(
        "{LIVE} AND {visible} AND (?1 IS NULL OR {MEMORY_SCOPE}=?1) AND (?2 IS NULL OR m.kind=?2)"
    );
    let total: i64 = c.query_row(
        &format!("SELECT count(*) FROM ({filter})"),
        params![&scope, kind],
        |r| r.get(0),
    )?;
    let mut s = c.prepare(&format!(
        "{filter} ORDER BY m.observed_at DESC, c.id DESC LIMIT ?3 OFFSET ?4"
    ))?;
    let mut memories: Vec<Value> = s
        .query_map(params![&scope, kind, limit as i64, offset as i64], row)?
        .collect::<rusqlite::Result<_>>()?;
    let list_ids: Vec<i64> = memories.iter().filter_map(|m| m["id"].as_i64()).collect();
    let tags_map = tags_for_ids(c, &list_ids)?;
    let origins_map = origins_for_ids(c, &list_ids)?;
    for m in &mut memories {
        let id = m["id"].as_i64().unwrap_or(0);
        m["tags"] = json!(tags_map.get(&id).cloned().unwrap_or_default());
        m["origin"] = json!(origins_map.get(&id).cloned());
    }
    let scopes: Vec<Value> = c
        .prepare(&format!(
            "SELECT {MEMORY_SCOPE}, count(*) FROM memories m JOIN sources s ON s.id=m.source_id
             WHERE s.status='indexed' AND {visible} GROUP BY {MEMORY_SCOPE} ORDER BY 2 DESC"
        ))?
        .query_map([], |r| {
            Ok(json!({"scope": r.get::<_, String>(0)?, "memories": r.get::<_, i64>(1)?}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(json!({"total": total, "offset": offset, "memories": memories, "scopes": scopes}))
}
