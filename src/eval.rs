//! Known-item retrieval benchmark over a Claude Mem database.
//!
//! Each sampled observation contributes queries taken from its title and its
//! first fact. Those fields are removed from the indexed text, so a method only
//! scores when it connects the query to the remaining narrative.

use crate::{
    config::Storage,
    hooks::{fts_query, phrases},
    store::{Record, Store},
};
use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{path::Path, time::Instant};

pub struct Query {
    pub kind: &'static str,
    pub text: String,
    pub target: i64,
    pub workspace: String,
}

pub type Method<'a> = (
    &'a str,
    Box<dyn Fn(&Store, &Query) -> Result<Vec<Record>> + 'a>,
);

pub fn prepare(upstream: &Path, data: &Path, sample: usize) -> Result<(Store, Vec<Query>)> {
    let storage = Storage::resolve(Some(data.to_owned()))?;
    let store = Store::open(&storage)?;
    crate::import::claude_mem(&store, upstream, None, None)?;
    let path = upstream.canonicalize()?;
    let source = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = source.prepare(
        "SELECT id, project, title, facts FROM observations
         WHERE narrative IS NOT NULL AND length(narrative) > 80 AND title IS NOT NULL ORDER BY id",
    )?;
    let rows: Vec<(i64, String, String, Option<String>)> = statement
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let step = (rows.len() / sample.max(1)).max(1);
    let mut queries = Vec::new();
    for (id, project, title, facts) in rows.into_iter().step_by(step).take(sample) {
        let key = format!("{}:observations:{id}", path.display());
        let target = store
            .id_for_key(&key)?
            .with_context(|| format!("imported record for {key}"))?;
        let workspace = format!("claude-mem:{project}");
        queries.push(Query {
            kind: "title",
            text: title,
            target,
            workspace: workspace.clone(),
        });
        let fact = facts
            .as_deref()
            .and_then(|facts| serde_json::from_str::<Vec<String>>(facts).ok())
            .and_then(|facts| facts.into_iter().next());
        if let Some(fact) = fact {
            queries.push(Query {
                kind: "fact",
                text: fact,
                target,
                workspace,
            });
        }
    }
    store.strip_lines(&["title: ", "subtitle: ", "facts: "])?;
    Ok((store, queries))
}

pub fn score(store: &Store, queries: &[Query], methods: &[Method<'_>]) -> Result<Value> {
    let mut report = serde_json::Map::new();
    for (name, method) in methods {
        let mut by_kind = serde_json::Map::new();
        for kind in ["title", "fact"] {
            let selected: Vec<_> = queries.iter().filter(|q| q.kind == kind).collect();
            let (mut hits1, mut hits5, mut hits10, mut reciprocal, mut empty) = (0, 0, 0, 0.0, 0);
            let started = Instant::now();
            for query in &selected {
                let results = method(store, query)?;
                empty += usize::from(results.is_empty());
                if let Some(rank) = results.iter().take(10).position(|r| r.id == query.target) {
                    hits1 += usize::from(rank == 0);
                    hits5 += usize::from(rank < 5);
                    hits10 += 1;
                    reciprocal += 1.0 / (rank as f64 + 1.0);
                }
            }
            let total = selected.len().max(1) as f64;
            let round = |value: f64| (value * 1000.0).round() / 1000.0;
            by_kind.insert(
                kind.to_owned(),
                json!({
                    "queries": selected.len(),
                    "recall@1": round(hits1 as f64 / total),
                    "recall@5": round(hits5 as f64 / total),
                    "recall@10": round(hits10 as f64 / total),
                    "mrr@10": round(reciprocal / total),
                    "no_results": round(empty as f64 / total),
                    "avg_ms": round(started.elapsed().as_secs_f64() * 1000.0 / total),
                }),
            );
        }
        report.insert((*name).to_owned(), Value::Object(by_kind));
    }
    Ok(Value::Object(report))
}

/// The lexical methods that ship today: MCP and CLI search, and prompt recall.
pub fn lexical_methods<'a>() -> Vec<Method<'a>> {
    vec![
        (
            "search",
            Box::new(|store: &Store, query: &Query| {
                crate::mcp::search(store, Some(&query.text), Some(&query.workspace), 10, None)
            }),
        ),
        (
            "recall_terms",
            Box::new(|store: &Store, query: &Query| {
                let words = phrases(&query.text, true);
                if words.is_empty() {
                    return Ok(vec![]);
                }
                store.search(Some(&fts_query(&words, " OR ")), Some(&query.workspace), 10)
            }),
        ),
    ]
}

/// Embed every stored record with `embedder` and return vector and hybrid methods.
pub fn embed_all(
    store: &Store,
    embedder: &crate::embed::Embedder,
    index: &mut crate::embed::Index,
) -> Result<()> {
    let started = Instant::now();
    let mut after = 0;
    loop {
        let batch = store.texts_after(after, 64)?;
        let Some(last) = batch.last() else { break };
        after = last.0;
        let texts: Vec<_> = batch.iter().map(|(_, _, body)| body.as_str()).collect();
        for ((id, workspace, _), vector) in batch.iter().zip(embedder.embed_documents(&texts)?) {
            index.insert(*id, workspace.clone(), workspace.clone(), vector);
        }
    }
    eprintln!(
        "{}: embedded {} records in {:.1}s",
        embedder.spec.name,
        index.len(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

pub fn embedding_methods<'a>(
    embedder: &'a crate::embed::Embedder,
    index: &'a crate::embed::Index,
) -> Vec<Method<'a>> {
    let vector = move |store: &Store, query: &Query, limit: usize| -> Result<Vec<i64>> {
        let _ = store;
        let embedded = embedder.embed_query(&query.text)?;
        Ok(index
            .search(
                &embedded,
                &crate::embed::Scope::Workspace(&query.workspace),
                limit,
            )
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    };
    vec![
        (
            "vector",
            Box::new(move |store: &Store, query: &Query| store.details(&vector(store, query, 10)?)),
        ),
        (
            "hybrid",
            Box::new(move |store: &Store, query: &Query| {
                let find = |text: &str, limit: usize| {
                    let probe = Query {
                        kind: query.kind,
                        text: text.to_owned(),
                        target: query.target,
                        workspace: query.workspace.clone(),
                    };
                    vector(store, &probe, limit).ok()
                };
                crate::mcp::search(
                    store,
                    Some(&query.text),
                    Some(&query.workspace),
                    10,
                    Some(&find),
                )
            }),
        ),
    ]
}

/// Top-1 similarity when the answer is in scope versus when a query is searched
/// in another project, where nothing should match. Recall thresholds come from this.
pub fn calibrate(
    queries: &[Query],
    embedder: &crate::embed::Embedder,
    index: &crate::embed::Index,
) -> Result<Value> {
    use crate::embed::Scope;
    let mut hits = Vec::new();
    let mut noise = Vec::new();
    for (position, query) in queries.iter().enumerate() {
        let vector = embedder.embed_query(&query.text)?;
        if let Some((id, score)) = index
            .search(&vector, &Scope::Workspace(&query.workspace), 1)
            .first()
            && *id == query.target
        {
            hits.push(*score);
        }
        let other = queries
            .iter()
            .cycle()
            .skip(position + 1)
            .take(queries.len())
            .find(|candidate| candidate.workspace != query.workspace);
        if let Some(other) = other
            && let Some((_, score)) = index
                .search(&vector, &Scope::Workspace(&other.workspace), 1)
                .first()
        {
            noise.push(*score);
        }
    }
    let percentiles = |mut values: Vec<f32>| {
        values.sort_by(f32::total_cmp);
        let at = |p: f64| {
            values
                .get(((values.len().max(1) - 1) as f64 * p).round() as usize)
                .map(|value| (f64::from(*value) * 1000.0).round() / 1000.0)
        };
        json!({"n": values.len(), "p05": at(0.05), "p10": at(0.10), "p50": at(0.5), "p90": at(0.9), "p95": at(0.95), "p99": at(0.99)})
    };
    Ok(json!({"correct_top1": percentiles(hits), "unrelated_top1": percentiles(noise)}))
}

/// Prompt recall replayed over a copy of a Mem in Black store.
///
/// Each sampled prompt runs through the real recall with the store cut back to
/// the records that existed before it, so no later record can be recalled or
/// shape term rarity. Deliveries are cleared before every prompt, so earlier
/// verdicts and repeats within a session do not hide a record.
///
/// A delivered record counts as used by the same rule the worker applies to
/// recalled summaries: a file it names appears in a later tool call of the
/// prompt's session within its next 60 records. A summary names its `Files:`;
/// any record names the paths with an extension it mentions outside temporary
/// directories. A record that names no file cannot be judged. Semantic matches
/// are not replayed.
pub fn replay(database: &Path, data: &Path, sample: usize) -> Result<Value> {
    std::fs::create_dir_all(data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(data, std::fs::Permissions::from_mode(0o700))?;
    }
    let original = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {}", database.display()))?;
    let storage = Storage::resolve(Some(data.to_owned()))?;
    original.execute(
        "VACUUM INTO ?1",
        [storage.database.to_string_lossy().as_ref()],
    )?;
    let store = Store::open(&storage)?;
    let copy = Connection::open(&storage.database)?;
    copy.execute("DELETE FROM deliveries", [])?;

    let mut statement = original.prepare(
        "SELECT p.id, p.source, p.session, p.body, p.workspace, p.project FROM events p
         WHERE p.kind = 'prompt' AND p.superseded_by IS NULL
           AND EXISTS (SELECT 1 FROM events l WHERE l.source = p.source
                         AND l.session = p.session AND l.id > p.id AND l.kind = 'tool')
         ORDER BY p.id DESC",
    )?;
    let prompts: Vec<(i64, String, String, String, String, String)> = statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let step = (prompts.len() / sample.max(1)).max(1);
    let mut later = original.prepare(
        "SELECT body FROM events WHERE source = ?1 AND session = ?2 AND id > ?3
           AND kind IN ('tool', 'assistant') ORDER BY id LIMIT 60",
    )?;

    let (mut replayed, mut recalled, mut helped) = (0, 0, 0);
    let mut kinds: std::collections::BTreeMap<String, [usize; 3]> = Default::default();
    let started = Instant::now();
    // Newest first, so cutting the copy back only ever deletes.
    for (id, source, session, prompt, root, project) in
        prompts.into_iter().step_by(step).take(sample)
    {
        copy.execute("DELETE FROM events WHERE id >= ?1", [id])?;
        let workspace = crate::workspace::Workspace {
            root,
            project,
            head: None,
            git_ref: None,
        };
        replayed += 1;
        crate::hooks::recall(&store, &workspace, &source, &session, &prompt, None)?;
        let delivered: Vec<(String, String)> = copy
            .prepare(
                "SELECT e.kind, e.body FROM deliveries d JOIN events e ON e.id = d.event_id
                 WHERE d.source = ?1 AND d.session = ?2 AND d.shown AND d.\"trigger\" = 'prompt'",
            )?
            .query_map([&source, &session], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        copy.execute("DELETE FROM deliveries", [])?;
        if delivered.is_empty() {
            continue;
        }
        recalled += 1;
        let tools: Vec<String> = later
            .query_map(rusqlite::params![source, session, id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut any_used = false;
        for (kind, body) in delivered {
            let files = named_files(&kind, &body);
            let used = tools
                .iter()
                .any(|text| files.iter().any(|file| text.contains(file.as_str())));
            any_used |= used;
            let counts = kinds.entry(kind).or_default();
            counts[0] += 1;
            counts[1] += usize::from(!files.is_empty());
            counts[2] += usize::from(used);
        }
        helped += usize::from(any_used);
    }
    let round = |value: f64| (value * 1000.0).round() / 1000.0;
    let share = |part: usize, whole: usize| round(part as f64 / whole.max(1) as f64);
    let mut by_kind = serde_json::Map::new();
    let (mut delivered, mut judged, mut used) = (0, 0, 0);
    for (kind, [count, judgeable, hits]) in &kinds {
        delivered += count;
        judged += judgeable;
        used += hits;
        by_kind.insert(
            kind.clone(),
            json!({
                "delivered": count,
                "judged": judgeable,
                "used": hits,
                "precision": share(*hits, *judgeable),
            }),
        );
    }
    Ok(json!({
        "prompts": replayed,
        "recall_rate": share(recalled, replayed),
        "deliveries": delivered,
        "deliveries_per_recall": round(delivered as f64 / recalled.max(1) as f64),
        "judged": judged,
        "used": used,
        "precision": share(used, judged),
        "prompts_with_a_used_record": share(helped, replayed),
        "avg_ms": round(started.elapsed().as_secs_f64() * 1000.0 / replayed.max(1) as f64),
        "by_kind": by_kind,
    }))
}

/// Files a record names: a summary's `Files:` and any path with an extension
/// outside temporary directories.
fn named_files(kind: &str, body: &str) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    if kind == "summary" {
        files.extend(
            crate::distill::summary_fact(body, "Files: ")
                .into_iter()
                .flat_map(|files| files.split(", "))
                .filter(|file| file.len() > 2)
                .map(str::to_owned),
        );
    }
    let body = body.split("\nEvidence ").next().unwrap_or(body);
    for token in body.split(|c: char| c.is_whitespace() || "'\"`()[]{}<>,;:=|".contains(c)) {
        let token = token.trim_end_matches('.');
        let Some((path, extension)) = token.rsplit_once('.') else {
            continue;
        };
        if path.contains('/')
            && (1..=5).contains(&extension.len())
            && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
            && !token.starts_with("/tmp/")
            && !token.contains("://")
            && !files.iter().any(|file| file == token)
        {
            files.push(token.to_owned());
        }
    }
    files
}
