//! Tools about events and test runs.

use super::{
    BOOT, CURSOR, CallCtx, END_MS, ErrorKind, LIMIT, Reply, SESSION, START_MS, ToolError, ToolSpec, cursor_digest,
    paginate, range_from, resolve_shown, to_value,
};
use crate::grants::Redaction;
use crate::params::{Args, Kind, Param};
use crate::shield::Shield;
use hypsicare_analyze::query::{EventCursor, EventHit, EventRequest, SessionQuery, TestEntry, TestState};
use hypsicare_core::{BootId, EventFilter, EventSource, EventTag, SessionId, Severity, TestKind};
use hypsicare_store::Order;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub(crate) const SEVERITIES: &[&str] =
    &["emergency", "alert", "critical", "error", "warning", "notice", "info", "debug"];
pub(crate) const SOURCES: &[&str] =
    &["kernel", "journal", "service", "file", "recorder", "test", "network", "hardware"];
pub(crate) const TAGS: &[&str] = &[
    "oom",
    "gpu_reset",
    "storage_timeout",
    "thermal",
    "mce",
    "pcie_aer",
    "edac",
    "lockup",
    "kernel_warn",
    "crash",
    "unit_failed",
    "net_link_down",
    "driver_reset",
    "panic",
    "filesystem_error",
    "watchdog",
];
const TEST_KINDS: &[&str] = &[
    "cpu_bench",
    "cpu_stress",
    "ram",
    "gpu_moose_bench",
    "gpu_stress",
    "gpu_compute",
    "vram",
    "storage_read",
    "storage_io",
    "storage_write",
    "net_guided",
    "net_throughput",
    "os_responsiveness",
    "combined",
];

pub(crate) const SEARCH_EVENTS: ToolSpec = ToolSpec {
    name: "search_events",
    title: "Search events",
    about: "Searches logged events (kernel, journal, service changes, hardware errors, test events, annotations) of one session, oldest first by default. Filter by boot, time range, minimum severity, sources, component, process, unit, text and tags. Each event carries its source and locator so findings can be traced back.",
    params: &[
        SESSION,
        BOOT,
        START_MS,
        END_MS,
        Param::opt("min_severity", Kind::Choice(SEVERITIES), "Only events at least this severe."),
        Param::opt("sources", Kind::List { max_items: 8, choices: Some(SOURCES) }, "Only these event sources."),
        Param::opt("component", Kind::Text { max: 200 }, "Exact component / syslog identifier."),
        Param::opt("process", Kind::Text { max: 200 }, "Exact process name."),
        Param::opt("unit", Kind::Text { max: 200 }, "Exact systemd unit."),
        Param::opt("text", Kind::Text { max: 200 }, "Case-insensitive substring of the message."),
        Param::opt(
            "tags",
            Kind::List { max_items: 16, choices: Some(TAGS) },
            "Events carrying any of these classifier tags.",
        ),
        Param::opt("order", Kind::Choice(&["oldest", "newest"]), "Sort order (default oldest first)."),
        Param::opt("count_total", Kind::Flag, "Also count all matches (slower; default false)."),
        LIMIT,
        CURSOR,
    ],
    run: search_events,
};

pub(crate) const LIST_TEST_RESULTS: ToolSpec = ToolSpec {
    name: "list_test_results",
    title: "List test results",
    about: "Lists the diagnostic test runs recorded in a session: kind, name, start and end, state, verdict, error count and scores. Compare Hypsi Bench scores (gpu_moose_bench, gpu_stress) only between runs with the same non-null scene_revision. A verdict of 'completed, no errors detected' is not proof that hardware is healthy. Unfinished runs are reported as interrupted.",
    params: &[
        SESSION,
        Param::opt("kind", Kind::Choice(TEST_KINDS), "Only this kind of test."),
        Param::opt("state", Kind::Choice(&["finished", "running", "unfinished"]), "Only runs in this state."),
        LIMIT,
        CURSOR,
    ],
    run: list_test_results,
};

pub(crate) const GET_TEST_RESULT: ToolSpec = ToolSpec {
    name: "get_test_result",
    title: "Get a test result",
    about: "Returns one recorded test run in full: parameters, verdict, mismatches (capped), scores, coverage, notes and findings.",
    params: &[SESSION, Param::req("run", Kind::Text { max: 120 }, "Run id from list_test_results.")],
    run: get_test_result,
};

fn pascal(snake: &str) -> String {
    snake
        .split('_')
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
        })
        .collect()
}

fn parse_enum<T: DeserializeOwned>(snake: &str) -> Result<T, ToolError> {
    serde_json::from_value(Value::String(pascal(snake))).map_err(|_| ToolError::invalid("unknown enumeration value"))
}

/// Builds an [`EventFilter`] from the common event arguments.
pub(crate) fn filter_from(args: &Args) -> Result<EventFilter, ToolError> {
    let boot = match args.str("boot") {
        Some(b) => Some(BootId::parse(b).map_err(|_| ToolError::invalid("`boot` is not a boot id"))?),
        None => None,
    };
    let mut sources = Vec::new();
    for s in args.list("sources") {
        sources.push(parse_enum::<EventSource>(s)?);
    }
    let mut tags = Vec::new();
    for t in args.list("tags") {
        tags.push(parse_enum::<EventTag>(t)?);
    }
    Ok(EventFilter {
        boot,
        range: range_from(args)?,
        min_severity: match args.str("min_severity") {
            Some(s) => Some(parse_enum::<Severity>(s)?),
            None => None,
        },
        sources,
        component: args.str("component").map(str::to_string),
        process: args.str("process").map(str::to_string),
        unit: args.str("unit").map(str::to_string),
        text: args.str("text").map(str::to_string),
        tags,
    })
}

const EVENT_CURSOR_TAG: &str = "mce1";
const FILTERED_CURSOR_TAG: &str = "mce2";
/// Events examined per call when identifier filters are set (a partial page with a cursor follows).
const SCAN_CAP: usize = 20_000;
/// Events examined when counting matches of identifier filters.
const COUNT_SCAN_CAP: usize = 50_000;
/// Events requested from the analysis layer per step of a filtered scan.
const SCAN_PAGE: usize = 500;

/// The client's free-text and identifier filters. They are matched against the *shielded* form of each
/// event, the same text the client is shown (redacted unless the grants turn redaction off), never against the
/// stored one: a match on stored text would let a client recover a redacted value one character at a time from
/// row counts, `total_matches` or cursors.
#[derive(Debug, Default)]
struct IdentFilter {
    text_lower: Option<String>,
    component: Option<String>,
    process: Option<String>,
    unit: Option<String>,
}

impl IdentFilter {
    fn is_empty(&self) -> bool {
        self.text_lower.is_none() && self.component.is_none() && self.process.is_none() && self.unit.is_none()
    }

    /// Splits the identifier filters off `f`; the rest goes to the analysis layer.
    fn split(f: &mut EventFilter) -> Self {
        Self {
            text_lower: f.text.take().map(|t| t.to_lowercase()),
            component: f.component.take(),
            process: f.process.take(),
            unit: f.unit.take(),
        }
    }

    fn matches(&self, shield: &Shield, hit: &EventHit) -> bool {
        let Ok(raw) = serde_json::to_value(&hit.event) else { return false };
        let red = shield.redacted_copy(&raw);
        let field = |k: &str| red.get(k).and_then(Value::as_str);
        if let Some(t) = &self.text_lower
            && !field("message").is_some_and(|m| m.to_lowercase().contains(t.as_str()))
        {
            return false;
        }
        let exact = |want: &Option<String>, k: &str| want.as_deref().is_none_or(|w| field(k) == Some(w));
        exact(&self.component, "component") && exact(&self.process, "process") && exact(&self.unit, "unit")
    }
}

/// Where a scan can resume: the analysis cursor that starts a page, and how many of its events to skip.
type ScanPos = (Option<EventCursor>, usize);

fn encode_scan_pos(digest: u64, pos: &ScanPos) -> String {
    let inner = pos.0.as_ref().map_or("-", EventCursor::as_str);
    format!("{FILTERED_CURSOR_TAG}.{digest:016x}.{}.{inner}", pos.1)
}

fn decode_scan_pos(cursor: Option<&str>, digest: u64) -> Result<ScanPos, ToolError> {
    let Some(c) = cursor else { return Ok((None, 0)) };
    let rest =
        c.strip_prefix(FILTERED_CURSOR_TAG).and_then(|r| r.strip_prefix('.')).ok_or_else(ToolError::bad_cursor)?;
    let mut it = rest.splitn(3, '.');
    let (Some(fp), Some(skip), Some(inner)) = (it.next(), it.next(), it.next()) else {
        return Err(ToolError::bad_cursor());
    };
    if u64::from_str_radix(fp, 16).ok() != Some(digest) {
        return Err(ToolError::bad_cursor());
    }
    let skip = skip.parse::<usize>().map_err(|_| ToolError::bad_cursor())?;
    if skip > SCAN_PAGE {
        return Err(ToolError::bad_cursor());
    }
    Ok((if inner == "-" { None } else { Some(EventCursor(inner.to_string())) }, skip))
}

/// One event as a result row. The message is **not** cut here: it is redacted first and cut to
/// `max_message_chars` afterwards (see [`super::cut_event_messages`]), because a cut before redaction can
/// leave a prefix of a hostname, an IP address or a serial number that no rule recognises any more. It is
/// bounded for cost only (`bound_strings`), far above the display length.
fn event_row(_ctx: &CallCtx<'_>, hit: &EventHit) -> Result<Value, ToolError> {
    to_value(hit)
}

/// Bytes the row will take once its message is cut to `max_chars` (what it will cost in the result).
fn shown_size(row: &Value, max_chars: usize) -> usize {
    let total = row.to_string().len();
    let excess = row
        .get("event")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .and_then(|m| m.char_indices().nth(max_chars).map(|(i, _)| m.len() - i))
        .unwrap_or(0);
    total.saturating_sub(excess)
}

/// The largest prefix of `rows` (at most `limit`) that fits the byte budget; at least one row.
fn fit_prefix(rows: &[Value], limit: usize, budget: usize, max_chars: usize) -> usize {
    let mut acc = 0;
    let mut n = 0;
    for r in rows.iter().take(limit) {
        acc += shown_size(r, max_chars);
        if acc > budget && n > 0 {
            break;
        }
        n += 1;
    }
    n
}

fn search_events(ctx: &CallCtx<'_>, args: &Args) -> Result<Reply, ToolError> {
    let id = ctx.session_arg(args.str("session"))?;
    let scope = ctx.scope_for(&id)?;
    let sq = ctx.query(scope).session(&id)?;
    let mut filter = filter_from(args)?;
    let ident = IdentFilter::split(&mut filter);
    let digest = cursor_digest("search_events", args, ctx.fingerprint());
    let order = if args.str("order") == Some("newest") { Order::Newest } else { Order::Oldest };
    if !ident.is_empty() {
        return search_filtered(ctx, args, &sq, &id, &filter, &ident, order, digest);
    }
    // The MCP cursor wraps the analysis layer's cursor, which is itself bound to scope, session and filter.
    let inner = match args.str("cursor") {
        None => None,
        Some(c) => {
            let rest =
                c.strip_prefix(EVENT_CURSOR_TAG).and_then(|r| r.strip_prefix('.')).ok_or_else(ToolError::bad_cursor)?;
            let (fp, inner) = rest.split_once('.').ok_or_else(ToolError::bad_cursor)?;
            if u64::from_str_radix(fp, 16).ok() != Some(digest) {
                return Err(ToolError::bad_cursor());
            }
            Some(EventCursor(inner.to_string()))
        }
    };
    let mut limit = ctx.limit(args);
    let budget = ctx.row_budget();
    for _attempt in 0..6 {
        let res = sq.events(&EventRequest {
            filter: filter.clone(),
            limit,
            cursor: inner.clone(),
            order,
            want_total: args.flag("count_total").unwrap_or(false),
        })?;
        let rows: Vec<Value> = res.events.iter().map(|h| event_row(ctx, h)).collect::<Result<_, _>>()?;
        let sizes: Vec<usize> = rows.iter().map(|r| shown_size(r, ctx.limits.max_message_chars)).collect();
        let total: usize = sizes.iter().sum();
        if total > budget && rows.len() > 1 {
            // Fewer rows, then ask again so that the cursor points after the last row we return.
            let mut acc = 0;
            let fit = sizes.iter().take_while(|n| {
                acc += **n;
                acc <= budget
            });
            limit = fit.count().max(1);
            continue;
        }
        let truncated = res.has_more;
        let next = res.next.as_ref().map(|c| format!("{EVENT_CURSOR_TAG}.{digest:016x}.{}", c.as_str()));
        let n = rows.len() as u64;
        return Ok(Reply {
            data: json!({
                "session": id,
                "events": rows,
                "total_matches": res.total,
                "total_is_lower_bound": res.total_is_lower_bound,
                "effective_range": res.effective_range,
                "range_clamped": res.range_clamped,
                "skipped_unreadable_frames": res.skipped_frames,
            }),
            rows: n,
            truncated,
            next_cursor: next,
            session: Some(id.clone()),
            range: res.effective_range,
            grants: ctx.access.grants_for(&id),
        });
    }
    Err(ToolError::new(ErrorKind::TooLarge, "events are too large to return; narrow the filter"))
}

/// `search_events` with free-text or identifier filters: the analysis layer applies the structured filter
/// (boot, range, severity, sources, tags) and this function applies the identifier filters to the
/// redacted events. Count, `has_more` and cursors therefore only ever depend on what the client can see.
#[allow(clippy::too_many_arguments)]
fn search_filtered(
    ctx: &CallCtx<'_>,
    args: &Args,
    sq: &SessionQuery,
    id: &SessionId,
    structured: &EventFilter,
    ident: &IdentFilter,
    order: Order,
    digest: u64,
) -> Result<Reply, ToolError> {
    let shield = ctx.shield();
    let limit = ctx.limit(args);
    let (mut page_cursor, mut skip) = decode_scan_pos(args.str("cursor"), digest)?;
    let mut found: Vec<(EventHit, ScanPos)> = Vec::new();
    let mut scanned = 0_usize;
    let mut stopped_at: Option<ScanPos> = None;
    let mut effective_range = None;
    let mut clamped = false;
    let mut skipped_frames = 0;
    let mut first = true;
    'pages: loop {
        let res = sq.events(&EventRequest {
            filter: structured.clone(),
            limit: SCAN_PAGE,
            cursor: page_cursor.clone(),
            order,
            want_total: false,
        })?;
        if first {
            effective_range = res.effective_range;
            clamped = res.range_clamped;
            first = false;
        }
        skipped_frames += res.skipped_frames;
        if skip > res.events.len() {
            return Err(ToolError::bad_cursor());
        }
        for (i, hit) in res.events.iter().enumerate().skip(skip) {
            if scanned >= SCAN_CAP {
                stopped_at = Some((page_cursor.clone(), i));
                break 'pages;
            }
            scanned += 1;
            if ident.matches(&shield, hit) {
                found.push((hit.clone(), (page_cursor.clone(), i)));
                if found.len() > limit {
                    break 'pages; // the extra row proves that more matches exist
                }
            }
        }
        skip = 0;
        match res.next {
            Some(c) => page_cursor = Some(c),
            None => break,
        }
    }
    let rows: Vec<Value> = found.iter().take(limit).map(|(h, _)| event_row(ctx, h)).collect::<Result<_, _>>()?;
    let keep = fit_prefix(&rows, limit, ctx.row_budget(), ctx.limits.max_message_chars);
    let rows = rows.into_iter().take(keep).collect::<Vec<_>>();
    let (truncated, next_pos) = match found.get(keep) {
        Some((_, pos)) => (true, Some(pos.clone())),
        None => (stopped_at.is_some(), stopped_at.clone()),
    };
    let (total, lower) = if args.flag("count_total").unwrap_or(false) {
        let (n, lower) = count_filtered(ctx, sq, structured, ident, order, &shield)?;
        (Some(n), lower)
    } else {
        (None, false)
    };
    let n = rows.len() as u64;
    Ok(Reply {
        data: json!({
            "session": id,
            "events": rows,
            "total_matches": total,
            "total_is_lower_bound": lower,
            "effective_range": effective_range,
            "range_clamped": clamped,
            "skipped_unreadable_frames": skipped_frames,
            "scan_limit_reached": stopped_at.is_some(),
            "filter_note": match ctx.access.redaction() {
                Redaction::On => "text, component, process and unit are matched against the redacted text shown to you (placeholders such as <host-1> are searchable; the original values are not).",
                Redaction::Off => "text, component, process and unit are matched against the text shown to you (recognised passwords, tokens and keys are replaced by placeholders and are not searchable).",
            },
        }),
        rows: n,
        truncated,
        next_cursor: next_pos.map(|p| encode_scan_pos(digest, &p)),
        session: Some(id.clone()),
        range: effective_range,
        grants: ctx.access.grants_for(id),
    })
}

/// Counts the events whose redacted form matches, scanning at most [`COUNT_SCAN_CAP`] events.
fn count_filtered(
    ctx: &CallCtx<'_>,
    sq: &SessionQuery,
    structured: &EventFilter,
    ident: &IdentFilter,
    order: Order,
    shield: &Shield,
) -> Result<(u64, bool), ToolError> {
    let mut n = 0_u64;
    let mut scanned = 0_usize;
    let mut cursor = None;
    loop {
        let res = sq.events(&EventRequest {
            filter: structured.clone(),
            limit: SCAN_PAGE,
            cursor: cursor.clone(),
            order,
            want_total: false,
        })?;
        for hit in &res.events {
            if scanned >= COUNT_SCAN_CAP || ctx.cancel.is_cancelled() {
                return Ok((n, true));
            }
            scanned += 1;
            if ident.matches(shield, hit) {
                n += 1;
            }
        }
        match res.next {
            Some(c) => cursor = Some(c),
            None => return Ok((n, false)),
        }
    }
}

fn test_summary(e: &TestEntry) -> Result<Value, ToolError> {
    let mut v = to_value(e)?;
    if let Some(o) = v.as_object_mut() {
        o.insert("mismatch_count_returned".into(), json!(e.mismatches.len()));
        // The notes are dropped below; this one changes what the scores mean.
        if hypsicare_core::view_was_moved(&e.notes) {
            o.insert("view_moved".into(), json!(true));
        }
        // Likewise: benchmark scores compare only between runs of one scene. `null`: not recorded.
        if matches!(e.kind, Some(TestKind::GpuMooseBench | TestKind::GpuStress)) {
            o.insert("scene_revision".into(), json!(hypsicare_core::scene_revision(&e.notes)));
        }
        for heavy in ["spec", "mismatches", "notes", "findings", "last_progress", "coverage"] {
            o.remove(heavy);
        }
    }
    Ok(v)
}

fn state_name(s: TestState) -> &'static str {
    match s {
        TestState::Finished => "finished",
        TestState::Running => "running",
        TestState::Unfinished => "unfinished",
    }
}

fn list_test_results(ctx: &CallCtx<'_>, args: &Args) -> Result<Reply, ToolError> {
    let id = ctx.session_arg(args.str("session"))?;
    let scope = ctx.scope_for(&id)?;
    let restricted = matches!(scope, hypsicare_analyze::Scope::CurrentView(_));
    let sq = ctx.query(scope).session(&id)?;
    let want_kind: Option<TestKind> = match args.str("kind") {
        Some(k) => Some(parse_enum(k)?),
        None => None,
    };
    let want_state = args.str("state");
    let res = sq.tests()?;
    let mut rows = Vec::new();
    for t in &res.tests {
        if want_kind.is_some_and(|k| t.kind != Some(k)) || want_state.is_some_and(|s| state_name(t.state) != s) {
            continue;
        }
        rows.push(test_summary(t)?);
    }
    let page = paginate(ctx, "list_test_results", args, rows)?;
    Ok(Reply {
        data: json!({
            "session": id,
            "tests": page.rows,
            "total": page.total,
            "view_restricted": restricted,
            "skipped_unreadable_frames": res.skipped_frames,
        }),
        rows: page.rows.len() as u64,
        truncated: page.truncated,
        next_cursor: page.next_cursor,
        session: Some(id.clone()),
        range: None,
        grants: ctx.access.grants_for(&id),
    })
}

/// Most mismatches returned for one test.
const MAX_MISMATCHES: usize = 100;

fn get_test_result(ctx: &CallCtx<'_>, args: &Args) -> Result<Reply, ToolError> {
    let id = ctx.session_arg(args.str("session"))?;
    let scope = ctx.scope_for(&id)?;
    let sq = ctx.query(scope).session(&id)?;
    let run = args.str("run").unwrap_or_default();
    let res = sq.tests()?;
    let shield = ctx.shield();
    let Some(raw_run) = resolve_shown(&shield, run, res.tests.iter().map(|t| t.run.0.as_str())) else {
        return Err(ToolError::not_shared());
    };
    let Some(entry) = res.tests.iter().find(|t| t.run.0 == raw_run) else { return Err(ToolError::not_shared()) };
    let mut entry = entry.clone();
    let cut = entry.mismatches.len() > MAX_MISMATCHES;
    entry.mismatches.truncate(MAX_MISMATCHES);
    let span = entry.span();
    let mut v = to_value(&entry)?;
    v["mismatches_truncated"] = Value::Bool(cut);
    let mut r = Reply::single(json!({"session": id, "test": v}));
    r.session = Some(id.clone());
    r.range = span;
    r.truncated = cut;
    r.grants = ctx.access.grants_for(&id);
    Ok(r)
}
