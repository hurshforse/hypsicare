//! Tools about what exists: the sharing scope, sessions, boots, metrics, inventory.

use super::{
    CURSOR, CallCtx, END_MS, ErrorKind, LIMIT, Reply, SESSION, START_MS, ToolError, ToolSpec, cursor_digest, fit,
    paginate, range_from, resolve_shown, to_value,
};
use crate::params::{Args, Kind, Param};
use hypsicare_analyze::Scope;
use hypsicare_analyze::query::SnapshotPick;
use hypsicare_core::{BootId, MetricId, TimeRange};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(crate) const GET_SHARING_SCOPE: ToolSpec = ToolSpec {
    name: "get_sharing_scope",
    title: "Sharing scope",
    about: "Shows what the user has shared with you right now: the active grants (what, until when) and which sessions are readable. Call this first to learn what you may ask for.",
    params: &[],
    run: get_sharing_scope,
};

pub(crate) const LIST_SESSIONS: ToolSpec = ToolSpec {
    name: "list_sessions",
    title: "List sessions",
    about: "Lists the recording sessions you may read, newest first, with their boots, state (active, ended cleanly, or unterminated: an unterminated session alone does not prove a crash), time span and last sample time.",
    params: &[LIMIT, CURSOR],
    run: list_sessions,
};

pub(crate) const LIST_BOOTS: ToolSpec = ToolSpec {
    name: "list_boots",
    title: "List boots",
    about: "Lists the boots (power-on to shutdown/crash) found in the shared recordings, newest first, with how each recording ended and the sessions that hold it. Use a boot id with search_events or get_incident_report.",
    params: &[LIMIT, CURSOR],
    run: list_boots,
};

pub(crate) const LIST_METRICS: ToolSpec = ToolSpec {
    name: "list_metrics",
    title: "List metrics",
    about: "Lists the metrics recorded in a session (id, unit, label, source, mapping confidence) that the grant lets you read.",
    params: &[
        SESSION,
        Param::opt(
            "prefix",
            Kind::Text { max: 120 },
            "Only metric ids starting with this, e.g. `gpu.0.` or `cpu.total`.",
        ),
        LIMIT,
        CURSOR,
    ],
    run: list_metrics,
};

pub(crate) const GET_METRIC_SERIES: ToolSpec = ToolSpec {
    name: "get_metric_series",
    title: "Metric series",
    about: "Returns one metric downsampled into buckets (min/max/avg per bucket) over a time range, with statistics over the whole range. Buckets with no samples are reported as missing; a missing value is never zero. Up to 2000 buckets can be asked for; they are returned in pages of `limit` buckets (default 200) with a `next_cursor`, and every page of one request shows the same buckets of the same range.",
    params: &[
        SESSION,
        Param::req("metric", Kind::Text { max: 160 }, "Metric id from list_metrics, e.g. `cpu.total.util`."),
        START_MS,
        END_MS,
        Param::opt(
            "buckets",
            Kind::Int { min: 1, max: 2000 },
            "Number of buckets over the whole range (default 60, at most 2000).",
        ),
        Param::opt("limit", Kind::Int { min: 1, max: MAX_BUCKET_PAGE as i64 }, "Buckets per page (default 200)."),
        CURSOR,
    ],
    run: get_metric_series,
};

pub(crate) const GET_INVENTORY: ToolSpec = ToolSpec {
    name: "get_inventory",
    title: "Hardware and OS inventory",
    about: "Returns a hardware/OS inventory snapshot stored in a session (CPU, memory, GPUs and drivers, storage, kernel, BIOS, ...). Large snapshots are returned as an outline of sections: ask again with `section`.",
    params: &[
        SESSION,
        Param::opt(
            "pick",
            Kind::Choice(&["last", "first", "at_or_before"]),
            "Which snapshot of the session (default last).",
        ),
        Param::opt(
            "at_ms",
            Kind::Int { min: 0, max: super::MAX_MS },
            "With pick=at_or_before: the wall time, unix ms.",
        ),
        Param::opt("section", Kind::Text { max: 80 }, "Only this top-level section of the snapshot, e.g. `gpus`."),
    ],
    run: get_inventory,
};

fn get_sharing_scope(ctx: &CallCtx<'_>, _args: &Args) -> Result<Reply, ToolError> {
    let grants: Vec<Value> = ctx
        .grants
        .iter()
        .map(|g| {
            let (kind, extra) = match &g.scope {
                Scope::All => ("all", Value::Null),
                Scope::Session { id } => ("session", json!({"session": id})),
                Scope::CurrentView(v) => (
                    "current_view",
                    json!({"session": v.session, "range": v.range, "metrics": v.metrics, "event_filter": v.filter}),
                ),
            };
            json!({
                "id": g.id,
                "label": g.label,
                "redaction": g.redaction,
                "kind": kind,
                "covers": g.scope.describe(),
                "detail": extra,
                "created_ms": g.created_ms,
                "expires_ms": g.expires_ms,
                "ms_remaining": g.expires_ms.map(|e| e.saturating_sub(ctx.now_ms)),
            })
        })
        .collect();
    let data = json!({
        "sharing": "on",
        "redaction": ctx.access.redaction(),
        "now_ms": ctx.now_ms,
        "grants": grants,
        "readable": {
            "all_sessions": ctx.access.is_all(),
            "sessions": if ctx.access.is_all() { Vec::new() } else { ctx.access.named_sessions() },
        },
        "ignored_overlapping_views": ctx.access.unmerged_views(),
        "unreadable_grant_entries": ctx.rejected_grants,
        "how_grants_combine": "Grants are a union. An `all` grant covers everything. For one session the widest grant wins (a whole-session grant beats a view). Several different views of one session are not merged: only the newest is used.",
    });
    let mut r = Reply::single(data);
    r.rows = grants_len(&r.data);
    r.grants = ctx.access.describe_grants();
    Ok(r)
}

fn grants_len(v: &Value) -> u64 {
    v["grants"].as_array().map_or(0, |a| a.len() as u64)
}

fn list_sessions(ctx: &CallCtx<'_>, args: &Args) -> Result<Reply, ToolError> {
    let rows: Vec<Value> = ctx.sessions()?.iter().map(to_value).collect::<Result<_, _>>()?;
    let page = paginate(ctx, "list_sessions", args, rows)?;
    Ok(Reply {
        data: json!({"sessions": page.rows, "total": page.total}),
        rows: page.rows_len(),
        truncated: page.truncated,
        next_cursor: page.next_cursor,
        session: None,
        range: None,
        grants: ctx.access.describe_grants(),
    })
}

fn list_boots(ctx: &CallCtx<'_>, args: &Args) -> Result<Reply, ToolError> {
    use hypsicare_analyze::query::BootSummary;
    let mut by_id: BTreeMap<BootId, BootSummary> = BTreeMap::new();
    for scope in ctx.access.scopes() {
        for b in ctx.query(scope).list_boots()? {
            match by_id.get_mut(&b.boot_id) {
                None => {
                    by_id.insert(b.boot_id.clone(), b);
                }
                Some(have) => {
                    for s in b.sessions {
                        if !have.sessions.contains(&s) {
                            have.sessions.push(s);
                        }
                    }
                    have.first_ms = have.first_ms.min(b.first_ms);
                    have.last_ms = have.last_ms.max(b.last_ms);
                }
            }
        }
    }
    let mut boots: Vec<BootSummary> = by_id.into_values().collect();
    boots.sort_by(|a, b| {
        (b.first_ms.is_some(), b.first_ms, &b.boot_id).cmp(&(a.first_ms.is_some(), a.first_ms, &a.boot_id))
    });
    let rows: Vec<Value> = boots.iter().map(to_value).collect::<Result<_, _>>()?;
    let page = paginate(ctx, "list_boots", args, rows)?;
    Ok(Reply {
        data: json!({"boots": page.rows, "total": page.total}),
        rows: page.rows_len(),
        truncated: page.truncated,
        next_cursor: page.next_cursor,
        session: None,
        range: None,
        grants: ctx.access.describe_grants(),
    })
}

fn list_metrics(ctx: &CallCtx<'_>, args: &Args) -> Result<Reply, ToolError> {
    let id = ctx.session_arg(args.str("session"))?;
    let scope = ctx.scope_for(&id)?;
    let sq = ctx.query(scope).session(&id)?;
    let prefix = args.str("prefix").unwrap_or("");
    let shield = ctx.shield();
    // The prefix is matched against the ids as they are shown (redacted), not as they are stored.
    let rows: Vec<Value> = sq
        .catalogue()?
        .iter()
        .filter(|m| shield.redact_str(m.id.as_str()).starts_with(prefix))
        .map(to_value)
        .collect::<Result<_, _>>()?;
    let page = paginate(ctx, "list_metrics", args, rows)?;
    Ok(Reply {
        data: json!({"session": id, "metrics": page.rows, "total": page.total}),
        rows: page.rows_len(),
        truncated: page.truncated,
        next_cursor: page.next_cursor,
        session: Some(id.clone()),
        range: None,
        grants: ctx.access.grants_for(&id),
    })
}

/// Most buckets in one page of a series.
const MAX_BUCKET_PAGE: usize = 1000;
const SERIES_CURSOR_TAG: &str = "ms1";

/// A page cursor of a series: the offset of the next bucket and the range the first page resolved to, so
/// that every page of one request is cut from the same buckets even while the session is still growing.
fn decode_series_cursor(cursor: Option<&str>, digest: u64) -> Result<Option<(usize, TimeRange)>, ToolError> {
    let Some(c) = cursor else { return Ok(None) };
    let parts: Vec<&str> = c.split('.').collect();
    let [tag, fp, off, start, end] = parts.as_slice() else { return Err(ToolError::bad_cursor()) };
    if *tag != SERIES_CURSOR_TAG || u64::from_str_radix(fp, 16).ok() != Some(digest) {
        return Err(ToolError::bad_cursor());
    }
    let off = off.parse::<usize>().map_err(|_| ToolError::bad_cursor())?;
    let (start, end) = match (start.parse::<i64>(), end.parse::<i64>()) {
        (Ok(s), Ok(e)) if e > s => (s, e),
        _ => return Err(ToolError::bad_cursor()),
    };
    Ok(Some((off, TimeRange::new(start, end))))
}

fn get_metric_series(ctx: &CallCtx<'_>, args: &Args) -> Result<Reply, ToolError> {
    let id = ctx.session_arg(args.str("session"))?;
    let scope = ctx.scope_for(&id)?;
    let sq = ctx.query(scope).session(&id)?;
    let wanted = args.str("metric").unwrap_or_default();
    let catalogue = sq.catalogue()?;
    let shield = ctx.shield();
    let metric = match resolve_shown(&shield, wanted, catalogue.iter().map(|m| m.id.as_str())) {
        Some(raw) => MetricId::new(raw),
        None => return Err(ToolError::not_shared()),
    };
    let buckets = args.int("buckets").and_then(|n| usize::try_from(n).ok()).unwrap_or(60);
    let digest = cursor_digest("get_metric_series", args, ctx.fingerprint());
    let resume = decode_series_cursor(args.str("cursor"), digest)?;
    let range = match &resume {
        Some((_, r)) => Some(*r),
        None => range_from(args)?,
    };
    let res = sq.series(&metric, range, buckets)?;
    let eff = res.range;
    let total = res.series.buckets.len();
    let offset = resume.map_or(0, |(o, _)| o);
    if offset > total || (offset == total && total > 0) {
        return Err(ToolError::bad_cursor());
    }
    let limit = args.int("limit").and_then(|n| usize::try_from(n).ok()).unwrap_or(200).clamp(1, MAX_BUCKET_PAGE);
    let budget = ctx.row_budget();
    let mut v = to_value(&res)?;
    let all: Vec<Value> = v["series"]["buckets"].as_array().cloned().unwrap_or_default();
    let mut page: Vec<Value> = Vec::new();
    let mut bytes = 0_usize;
    for b in all.iter().skip(offset) {
        let n = b.to_string().len();
        if page.len() >= limit || (!page.is_empty() && bytes + n > budget) {
            break;
        }
        bytes += n;
        page.push(b.clone());
    }
    let end = offset + page.len();
    let more = end < total;
    v["series"]["buckets"] = Value::Array(page);
    v["page"] = json!({"offset": offset, "returned": end - offset, "buckets_total": total});
    let mut r = Reply::single(v);
    r.truncated = more;
    r.next_cursor = more.then(|| format!("{SERIES_CURSOR_TAG}.{digest:016x}.{end}.{}.{}", eff.start_ms, eff.end_ms));
    r.session = Some(id.clone());
    r.range = Some(eff);
    r.grants = ctx.access.grants_for(&id);
    Ok(r)
}

fn get_inventory(ctx: &CallCtx<'_>, args: &Args) -> Result<Reply, ToolError> {
    let id = ctx.session_arg(args.str("session"))?;
    let scope = ctx.scope_for(&id)?;
    let restricted = matches!(scope, Scope::CurrentView(_));
    let sq = ctx.query(scope).session(&id)?;
    let list = sq.inventory()?;
    let readable: Vec<_> = list.entries.iter().filter(|e| e.snapshot.is_some()).collect();
    let pick = match args.str("pick").unwrap_or("last") {
        "first" => SnapshotPick::First,
        "at_or_before" => match args.int("at_ms") {
            Some(ms) => SnapshotPick::AtOrBefore { ms },
            None => return Err(ToolError::invalid("pick=at_or_before needs `at_ms`")),
        },
        _ => SnapshotPick::Last,
    };
    let chosen = match pick {
        SnapshotPick::First => readable.first().copied(),
        SnapshotPick::Last => readable.last().copied(),
        SnapshotPick::AtOrBefore { ms } => {
            let when =
                |e: &hypsicare_analyze::query::InventoryEntry| e.taken_at.map(|t| t.wall_ms).or(e.approx_wall_ms);
            readable.iter().rev().find(|e| when(e).is_some_and(|w| w <= ms)).copied()
        }
    };
    let grants = ctx.access.grants_for(&id);
    let Some(entry) = chosen else {
        let mut r = Reply::single(json!({
            "session": id,
            "inventory": null,
            "snapshots_available": readable.len(),
            "view_restricted": restricted,
            "missing": "no readable inventory snapshot matches (the recording holds none, or the sharing view hides it)",
        }));
        r.rows = 0;
        r.session = Some(id);
        r.grants = grants;
        return Ok(r);
    };
    let snapshot = entry.snapshot.clone().unwrap_or(Value::Null);
    let section = args.str("section");
    let sections = snapshot.get("sections").cloned().unwrap_or(Value::Null);
    let available: Vec<String> = sections.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let mut outline = false;
    let (body, shrunk) = fit(ctx, |attempt| {
        let wanted = match section {
            Some(s) => sections
                .get(s)
                .cloned()
                .ok_or_else(|| ToolError::new(ErrorKind::NotApplicable, "the snapshot has no such section"))?,
            None => snapshot.clone(),
        };
        if attempt == 0 {
            return Ok(wanted);
        }
        outline = true;
        Ok(outline_of(&wanted, 3 - attempt))
    })?;
    let mut r = Reply::single(json!({
        "session": id,
        "snapshot": {
            "schema": entry.schema,
            "taken_at": entry.taken_at,
            "approx_wall_ms": entry.approx_wall_ms,
            "provenance": entry.provenance,
        },
        "section": section,
        "inventory": body,
        "available_sections": available,
        "is_outline": outline,
        "outline_hint": if outline { "The snapshot is too large to return whole: this is an outline with byte sizes. Ask again with `section` set to one of available_sections." } else { "" },
        "snapshots_available": readable.len(),
        "view_restricted": restricted,
    }));
    r.truncated = shrunk;
    r.session = Some(id);
    r.grants = grants;
    Ok(r)
}

/// Replaces a large JSON value by its shape: object keys with sizes, to `depth` levels.
fn outline_of(v: &Value, depth: u32) -> Value {
    match v {
        Value::Object(o) if depth > 0 => {
            Value::Object(o.iter().map(|(k, x)| (k.clone(), outline_of(x, depth - 1))).collect())
        }
        Value::Array(a) => json!({"array_len": a.len(), "bytes": v.to_string().len()}),
        Value::Object(_) => json!({"object": true, "bytes": v.to_string().len()}),
        other if other.to_string().len() > 80 => json!({"bytes": other.to_string().len()}),
        other => other.clone(),
    }
}

impl super::Page {
    pub(crate) fn rows_len(&self) -> u64 {
        self.rows.len() as u64
    }
}
