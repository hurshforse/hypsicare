//! The AI access view, headless: the grant wizard writes the sharing file the MCP server's own access code
//! accepts for exactly that scope, revocation is immediate, expiry options, the redaction preview over a
//! real dry run, the audit table fed by the real MCP audit writer, the statement of what the AI can never
//! do, and demo mode (which never writes a sharing file). Everything lives under a temporary home.
#![allow(clippy::unwrap_used, missing_docs)]

mod common;
mod view_investigate_support;
mod view_sweep_support;

use egui_kittest::kittest::Queryable;

use hypsicare_analyze::Scope;
use hypsicare_app::state::ExportEntry;
use hypsicare_app::views::AiAccessView;
use hypsicare_core::{EndReason, EventFilter, EventSource, MetricId, Paths, SessionId, Severity, TimeRange, Unit};
use hypsicare_mcp::access::Access;
use hypsicare_mcp::grants::{GrantStore, Redaction};
use hypsicare_mcp::{Connection, McpServer, ServerConfig, Transport};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use view_investigate_support::*;

const SIZE: (f32, f32) = (1280.0, 3200.0);
type H = egui_kittest::Harness<'static, Rig<AiAccessView>>;

/// The planted identifiers of the recorded warning.
const PLANTED_LINE: &str = "link up 192.168.7.44 from aa:bb:cc:dd:ee:ff for bob@example.org";

fn view() -> AiAccessView {
    AiAccessView::with_refresh(Duration::from_millis(60))
}

/// One finished recording with a metric, a planted warning and a plain one.
fn recording(home: &Home) -> SessionId {
    let store = home.store();
    let mut r = Rec::start(&store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.run(T0, T0 + 10 * MIN, 5 * SEC, |_| vec![("cpu.total.util", 25.0)]);
    r.event(T0 + 3 * MIN, Severity::Warning, EventSource::Journal, PLANTED_LINE, &[]);
    r.event(T0 + 4 * MIN, Severity::Info, EventSource::Journal, "nothing special", &[]);
    r.finish(EndReason::CleanStop)
}

fn range() -> TimeRange {
    TimeRange::new(T0 + 2 * MIN, T0 + 8 * MIN)
}

fn filter() -> EventFilter {
    EventFilter { min_severity: Some(Severity::Warning), ..EventFilter::any() }
}

/// What the shell collected: a brushed range, one metric and a severity filter, on `session`.
fn collect_view(r: &mut Rig<AiAccessView>, session: &SessionId) {
    r.state.selected_session = Some(session.clone());
    r.state.export.range = Some(range());
    r.state.export.add(ExportEntry::Metric { metric: MetricId::new("cpu.total.util"), range: range() });
    r.state.export.event_filter = Some(filter());
}

fn rig_stored(home: &Home, setup: impl FnOnce(&mut Rig<AiAccessView>)) -> H {
    let mut h = rig(view(), home, false, SIZE);
    setup(h.state_mut());
    h.state_mut().reshow();
    h
}

fn click(h: &mut H, label: &str) {
    h.get_by_label(label).click();
    steps(h, 3);
}

/// Walks the wizard from step 1 with the given expiry to the confirmation, then confirms the dialog.
fn share(h: &mut H, expiry_label: &str) {
    click(h, "Next: expiry");
    click(h, expiry_label);
    click(h, "Next: redaction preview");
    assert!(pump(h, |h| has_part(h, "Dry run over the shared scope")), "{:?}", texts(h));
    click(h, "Next: confirm");
    assert!(h.state().state.confirm.pending().is_none(), "nothing is asked before the user presses Share");
    click(h, "Share");
    assert_eq!(h.state().state.confirm.pending().map(|p| p.id.as_str()), Some("ai-access-share"));
    h.state_mut().state.confirm.confirm();
}

fn paths(home: &Home) -> Paths {
    home.paths.clone()
}

fn active_access(home: &Home) -> Access {
    let file = GrantStore::new(&paths(home)).load().unwrap();
    Access::from_grants(&file.active(NOW_MS + 1))
}

fn connection(home: &Home) -> Connection {
    let cfg = ServerConfig { clock: Arc::new(|| NOW_MS + 1), ..ServerConfig::default() };
    let conn = McpServer::new(&home.paths, cfg).connection(Transport::Stdio);
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test-assistant","version":"9.9"}}});
    assert!(conn.handle(init.to_string().as_bytes()).is_some());
    let _ = conn.handle(json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string().as_bytes());
    conn
}

/// Calls a tool; returns `(is_error, text)`.
fn call(conn: &Connection, id: i64, tool: &str, args: Value) -> (bool, String) {
    let msg = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":args}});
    let reply: Value = serde_json::from_str(&conn.handle(msg.to_string().as_bytes()).unwrap()).unwrap();
    let r = &reply["result"];
    (r["isError"].as_bool().unwrap_or(false), r["content"][0]["text"].as_str().unwrap_or("").to_string())
}

#[test]
fn without_grants_sharing_is_off_and_the_limits_are_stated() {
    let home = Home::new();
    let mut h = rig_stored(&home, |_| {});
    assert!(pump(&mut h, |h| has(h, "Sharing is OFF")), "{:?}", texts(&h));
    for t in [
        "What an AI assistant can never do",
        "\u{2022} Run commands on this computer",
        "\u{2022} Read arbitrary files: only the recorded data you share here",
        "\u{2022} Control services or change any setting",
        "\u{2022} Start tests or put any load on the machine",
        "Claude Desktop",
        "Claude Code",
        "Remote (HTTP)",
        "ChatGPT",
        "Start sharing\u{2026}",
        "No AI client has made a call yet.",
    ] {
        assert!(has(&h, t), "{t:?} missing in {:?}", texts(&h));
    }
    assert!(!home.paths.sharing_file().exists(), "looking never writes the sharing file");
}

#[test]
fn the_wizard_writes_a_grant_the_mcp_access_code_accepts_for_exactly_that_scope_and_revoke_ends_it() {
    let home = Home::new();
    let session = recording(&home);
    let other = SessionId::new(T0 + 99_000, 99);
    let mut h = rig_stored(&home, |r| collect_view(r, &session));
    // arriving with a selection opens the wizard on it
    assert!(pump(&mut h, |h| has_part(h, "Session ") && has(h, "Next: expiry")), "{:?}", texts(&h));
    assert!(has_part(&h, "Metrics: 1 (cpu.total.util)"), "{:?}", texts(&h));
    assert!(has_part(&h, "Events: warning or worse"));
    assert!(!home.paths.sharing_file().exists(), "nothing is written before the explicit confirmation");

    share(&mut h, "1 hour");
    assert!(pump(&mut h, |h| has_part(h, "Sharing: current view until")), "{:?}", texts(&h));

    let expected = Scope::view(session.clone(), range(), &filter(), vec![MetricId::new("cpu.total.util")]);
    let file = GrantStore::new(&paths(&home)).load().unwrap();
    assert_eq!(file.grants.len(), 1);
    assert_eq!(file.grants[0].scope, expected, "the grant is the view that was shown, no wider");
    assert_eq!(file.grants[0].expires_ms, Some(NOW_MS + 60 * MIN));
    let access = active_access(&home);
    assert_eq!(access.scope_for(&session), Some(expected));
    assert_eq!(access.scope_for(&other), None, "another session stays closed");
    // and the real server agrees
    let conn = connection(&home);
    let (err, text) = call(&conn, 10, "get_sharing_scope", json!({}));
    assert!(!err, "{text}");
    assert!(text.contains(session.as_str()), "{text}");

    // Revoke: the very next call is refused
    click(&mut h, "Revoke");
    assert!(pump(&mut h, |h| has(h, "Sharing is OFF")), "{:?}", texts(&h));
    assert_eq!(active_access(&home).scope_for(&session), None);
    let (err, _) = call(&conn, 11, "list_sessions", json!({}));
    assert!(err, "a revoked grant never works again");
    assert!(GrantStore::new(&paths(&home)).load().unwrap().grants[0].revoked);
}

#[test]
fn one_whole_session_and_everything_make_their_own_scopes() {
    let home = Home::new();
    let session = recording(&home);
    let mut h = rig_stored(&home, |_| {});
    assert!(pump(&mut h, |h| has(h, "Sharing is OFF")));
    click(&mut h, "Start sharing\u{2026}");
    click(&mut h, "One whole session");
    share(&mut h, "15 minutes");
    assert!(pump(&mut h, |h| has_part(h, "Sharing: one session until")), "{:?}", texts(&h));
    assert_eq!(active_access(&home).scope_for(&session), Some(Scope::Session { id: session.clone() }));
    // a second grant over everything: the status switches to the count
    click(&mut h, "Start sharing\u{2026}");
    click(&mut h, "Everything retained");
    assert!(has_part(&h, "Every stored recording, including ones recorded later"));
    share(&mut h, "Until I revoke it");
    assert!(pump(&mut h, |h| has(h, "Sharing: 2 grants active")), "{:?}", texts(&h));
    assert!(active_access(&home).is_all());
    // Revoke all is immediate and writes both
    click(&mut h, "Revoke all");
    assert!(pump(&mut h, |h| has(h, "Sharing is OFF")), "{:?}", texts(&h));
    assert!(active_access(&home).is_empty());
    assert_eq!(GrantStore::new(&paths(&home)).load().unwrap().grants.len(), 2, "revoked grants are kept as history");
}

#[test]
fn the_expiry_options_set_the_expiry_in_the_sharing_file() {
    let home = Home::new();
    let _ = recording(&home);
    let mut h = rig_stored(&home, |_| {});
    assert!(pump(&mut h, |h| has(h, "Sharing is OFF")));
    let mut expected = Vec::new();
    for (label, expiry) in [
        ("15 minutes", Some(NOW_MS + 15 * MIN)),
        ("1 hour", Some(NOW_MS + 60 * MIN)),
        ("24 hours", Some(NOW_MS + 24 * 60 * MIN)),
        ("Until I revoke it", None),
    ] {
        click(&mut h, "Start sharing\u{2026}");
        click(&mut h, "Everything retained");
        share(&mut h, label);
        expected.push(expiry);
        assert!(
            pump(&mut h, |_| GrantStore::new(&home.paths).load().is_ok_and(|f| f.grants.len() == expected.len())),
            "{label}"
        );
        // the message is a toast; the page itself shows what is shared
        assert!(pump(&mut h, |h| has_part(h, "Sharing: ")), "{:?}", texts(&h));
    }
    let got: Vec<Option<i64>> =
        GrantStore::new(&home.paths).load().unwrap().grants.iter().map(|g| g.expires_ms).collect();
    assert_eq!(got, expected);
    // the list is read again in the background: wait for it rather than for the notice of an earlier grant
    assert!(pump(&mut h, |h| has_part(h, "until revoked")), "{:?}", texts(&h));
    // a grant that has ended no longer works, whatever the file still says
    let late = GrantStore::new(&home.paths).load().unwrap();
    assert_eq!(late.active(NOW_MS + 16 * MIN).len(), 3, "the 15 minute grant has ended");
}

#[test]
fn a_new_grant_shows_identifying_details_unless_the_setting_is_ticked_and_an_older_redacted_grant_is_named() {
    let home = Home::new();
    let session = recording(&home);
    let mut h = rig_stored(&home, |_| {});
    assert!(pump(&mut h, |h| has(h, "Sharing is OFF")), "{:?}", texts(&h));
    let hide = "Hide identifying details from AI clients";
    let message = |h: &H, id: i64| {
        let _ = h;
        let (is_error, text) = call(&connection(&home), id, "search_events", json!({"session": session.as_str()}));
        assert!(!is_error, "{text}");
        text
    };

    // left alone: off, and the screen says what that shows
    click(&mut h, "Start sharing\u{2026}");
    click(&mut h, "Everything retained");
    click(&mut h, "Next: expiry");
    click(&mut h, "Next: redaction preview");
    assert!(pump(&mut h, |h| has_part(h, "Dry run over the shared scope")), "{:?}", texts(&h));
    assert!(has_part(&h, "will see these as recorded"), "{:?}", texts(&h));
    assert!(has_part(&h, "Passwords, tokens and keys that Hypsicare recognises are still hidden"));
    assert!(!has_part(&h, "Examples (recorded text"));
    click(&mut h, "Next: confirm");
    click(&mut h, "Share");
    h.state_mut().state.confirm.confirm();
    assert!(pump(&mut h, |_| !active_access(&home).is_empty()), "{:?}", texts(&h));
    assert_eq!(active_access(&home).redaction(), Redaction::Off);
    assert!(message(&h, 2).contains("192.168.7.44"));
    assert!(pump(&mut h, |h| has_part(h, "identifying details shown")), "{:?}", texts(&h));

    // ticked: a redacted grant, and the server redacts while it is active
    click(&mut h, "Start sharing\u{2026}");
    click(&mut h, "Everything retained");
    click(&mut h, "Next: expiry");
    click(&mut h, "Next: redaction preview");
    click(&mut h, hide);
    assert!(pump(&mut h, |h| has_part(h, "Examples (recorded text")), "{:?}", texts(&h));
    assert!(!has_part(&h, "will see these as recorded"));
    click(&mut h, "Next: confirm");
    click(&mut h, "Share");
    h.state_mut().state.confirm.confirm();
    assert!(pump(&mut h, |_| GrantStore::new(&paths(&home)).load().unwrap().grants.len() == 2));
    assert_eq!(active_access(&home).redaction(), Redaction::On);
    assert!(!message(&h, 3).contains("192.168.7.44"));

    // the next wizard starts off again and says that the redacted grant still wins
    assert!(pump(&mut h, |h| has_part(h, "identifying details hidden")), "{:?}", texts(&h));
    click(&mut h, "Start sharing\u{2026}");
    click(&mut h, "Everything retained");
    click(&mut h, "Next: expiry");
    click(&mut h, "Next: redaction preview");
    assert!(pump(&mut h, |h| has_part(h, "1 active grant still hides identifying details")), "{:?}", texts(&h));
}

#[test]
fn the_redaction_preview_counts_planted_identifiers_and_shows_before_and_after() {
    let home = Home::new();
    let session = recording(&home);
    let mut h = rig_stored(&home, |r| collect_view(r, &session));
    assert!(pump(&mut h, |h| has(h, "Next: expiry")));
    click(&mut h, "Next: expiry");
    click(&mut h, "Next: redaction preview");
    click(&mut h, "Hide identifying details from AI clients");
    assert!(pump(&mut h, |h| has(h, "Replaced before an AI client sees the text")), "{:?}", texts(&h));
    for t in ["IP addresses", "MAC addresses", "email addresses"] {
        assert!(has(&h, t), "{t:?} missing in {:?}", texts(&h));
    }
    let before = texts(&h).into_iter().find(|t| t.starts_with("before  ")).expect("a before line");
    let after = texts(&h).into_iter().find(|t| t.starts_with("after   ")).expect("an after line");
    assert!(
        before.contains("192.168.7.44") && before.contains("aa:bb:cc:dd:ee:ff") && before.contains("bob@example.org")
    );
    assert!(
        !after.contains("192.168.7.44") && !after.contains("aa:bb:cc:dd:ee:ff") && !after.contains("bob@example.org"),
        "{after}"
    );
    // the counts are non-zero numbers, not a row of zeros: every listed category has at least one replacement
    let preview_text = texts(&h).join("\n");
    assert!(!preview_text.contains("No identifiers were found in the sample"));
}

#[test]
fn the_counts_follow_the_data_a_recording_without_addresses_lists_no_address_category() {
    let home = Home::new();
    let store = home.store();
    let mut r = Rec::start(&store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.run(T0, T0 + 2 * MIN, 5 * SEC, |_| vec![("cpu.total.util", 25.0)]);
    r.event(T0 + MIN, Severity::Warning, EventSource::Journal, "plain words only", &[]);
    r.finish(EndReason::CleanStop);
    let mut h = rig_stored(&home, |_| {});
    assert!(pump(&mut h, |h| has(h, "Sharing is OFF")));
    click(&mut h, "Start sharing\u{2026}");
    click(&mut h, "Everything retained");
    click(&mut h, "Next: expiry");
    click(&mut h, "Next: redaction preview");
    assert!(pump(&mut h, |h| has_part(h, "Dry run over the shared scope")), "{:?}", texts(&h));
    for absent in ["IP addresses", "MAC addresses", "email addresses"] {
        assert!(!has(&h, absent), "{absent} counted without any in the data");
    }
    assert!(!has_part(&h, "before  "), "no example line is invented");
}

#[test]
fn the_audit_table_lists_what_the_real_server_logged_and_refreshes_by_itself() {
    let home = Home::new();
    let session = recording(&home);
    let mut h = rig_stored(&home, |_| {});
    assert!(pump(&mut h, |h| has(h, "No AI client has made a call yet.")));
    // no grant yet: the call is refused and logged
    let conn = connection(&home);
    let (err, _) = call(&conn, 20, "list_sessions", json!({}));
    assert!(err);
    assert!(pump(&mut h, |h| has_part(h, "Refused")), "the refusal shows up without reloading: {:?}", texts(&h));
    assert!(has(&h, "test-assistant 9.9"));
    assert!(has(&h, "list_sessions"));
    // now a grant and a call that returns data
    GrantStore::new(&home.paths)
        .create_grant(
            Scope::Session { id: session },
            "audit test",
            NOW_MS,
            Some(NOW_MS + 10 * MIN),
            hypsicare_mcp::Redaction::On,
        )
        .unwrap();
    let (err, text) = call(&conn, 21, "list_sessions", json!({}));
    assert!(!err, "{text}");
    assert!(pump(&mut h, |h| has(h, "Returned data")), "{:?}", texts(&h));
    assert!(has_part(&h, "audit test"), "the grant is shown by its label: {:?}", texts(&h));
    assert!(has_part(&h, "calls shown"));
    // the filter narrows
    h.get_by_role_and_label(egui::accesskit::Role::ComboBox, "Show").click();
    steps(&mut h, 3);
    h.get_by_label("Refused").click();
    steps(&mut h, 3);
    assert!(!has(&h, "Returned data"), "{:?}", texts(&h));
    assert!(has_part(&h, "Refused: "));
}

#[test]
fn a_sharing_file_that_cannot_be_trusted_reads_as_off_with_the_reason() {
    let home = Home::new();
    std::fs::create_dir_all(home.paths.config_dir()).unwrap();
    std::fs::write(home.paths.sharing_file(), b"{ not json").unwrap();
    std::fs::set_permissions(home.paths.sharing_file(), std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let mut h = rig_stored(&home, |_| {});
    assert!(pump(&mut h, |h| has(h, "Sharing is OFF")), "{:?}", texts(&h));
    assert!(has_part(&h, "The sharing file cannot be trusted, so nothing is shared"), "{:?}", texts(&h));
}

#[test]
fn the_help_tabs_use_the_real_program_path_or_say_it_is_missing_and_start_no_listener() {
    let home = Home::new();
    let mut h = rig_stored(&home, |_| {});
    assert!(pump(&mut h, |h| has(h, "Sharing is OFF")));
    // the test binary has no hypsicare-mcp next to it and none is on PATH: the view says so and never invents a path
    assert!(has_part(&h, "hypsicare-mcp was not found next to Hypsicare or in PATH"), "{:?}", texts(&h));
    assert!(has_part(&h, "\"command\": \"hypsicare-mcp\""), "{:?}", texts(&h));
    click(&mut h, "Claude Code");
    assert!(has_part(&h, "claude mcp add hypsicare"));
    click(&mut h, "Remote (HTTP)");
    assert!(has(&h, "There is no public listener, and none by default."));
    assert!(has_part(&h, "No token has been issued yet"));
    assert!(has_part(&h, "hypsicare-mcp token show"));
    assert!(has_part(&h, "hypsicare-mcp serve-http --port 7421"));
    assert!(has_part(&h, "\"url\": \"http://127.0.0.1:7421/mcp\""));
    assert!(!has_part(&h, "Bearer ghp_"), "no token is ever printed");
    click(&mut h, "ChatGPT");
    assert!(has_part(&h, "Hypsicare has no public address"));
    assert!(!home.paths.config_dir().join("mcp-http-token").exists(), "the GUI never creates a token");
}

#[test]
fn an_issued_token_is_reported_without_being_shown() {
    let home = Home::new();
    let store = hypsicare_mcp::token::TokenStore::new(&home.paths);
    let token = store.rotate().unwrap();
    let mut h = rig_stored(&home, |_| {});
    assert!(pump(&mut h, |h| has(h, "Sharing is OFF")));
    click(&mut h, "Remote (HTTP)");
    assert!(has_part(&h, "A token has been issued"), "{:?}", texts(&h));
    assert!(has_part(&h, "hypsicare-mcp token rotate"));
    assert!(!texts(&h).iter().any(|t| t.contains(&token)), "the token is not on screen");
}

#[test]
fn demo_mode_shows_every_state_and_never_writes_a_sharing_file() {
    let home = Home::new();
    let mut h = rig(view(), &home, true, SIZE);
    assert!(pump(&mut h, |h| has_part(h, "Sharing: current view until")), "{:?}", texts(&h));
    assert!(has_part(&h, "GPU freezes"));
    assert!(has_part(&h, "Past grants (2)"));
    assert!(has_part(&h, "Refused: outside the shared scope"));
    assert!(has(&h, "Returned data"));
    // create and revoke in memory
    click(&mut h, "Start sharing\u{2026}");
    click(&mut h, "Everything retained");
    share(&mut h, "1 hour");
    assert!(pump(&mut h, |h| has(h, "Sharing: 2 grants active")), "{:?}", texts(&h));
    click(&mut h, "Revoke all");
    assert!(pump(&mut h, |h| has(h, "Sharing is OFF")), "{:?}", texts(&h));
    assert!(!home.paths.sharing_file().exists(), "demo grants never reach the real sharing file");
}

/// Renders the wizard's redaction step to PNGs for the look-and-fix rounds. Run on purpose:
/// `cargo test -p hypsicare-app --test view_ai_access shots -- --ignored` with no display.
#[test]
#[ignore = "writes screenshots under target/ui-shots; run on purpose"]
fn shots() {
    for (name, theme) in [
        ("dark", hypsicare_app::theme::Theme::dark()),
        ("light", hypsicare_app::theme::Theme::light()),
        ("black", hypsicare_app::theme::Theme::black()),
    ] {
        let home = Home::new();
        let session = recording(&home);
        let mut h = rig_full(view(), &home, false, (1280.0, 1500.0), true, true);
        h.state_mut().state.theme = theme;
        collect_view(h.state_mut(), &session);
        h.state_mut().reshow();
        assert!(pump(&mut h, |h| has(h, "Next: expiry")));
        click(&mut h, "Next: expiry");
        click(&mut h, "Next: redaction preview");
        assert!(pump(&mut h, |h| has(h, "Replaced before an AI client sees the text")));
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-shots");
        std::fs::create_dir_all(&dir).expect("dir");
        h.render().expect("render").save(dir.join(format!("ai-access-wizard-{name}.png"))).expect("save");
    }
}

/// Pictures of each wizard step and the narrow audit trail:
/// `cargo test -p hypsicare-app --test view_ai_access app_shots -- --ignored`.
#[test]
#[ignore = "writes screenshots under target/ui-shots; run on purpose"]
fn app_shots() {
    let (mut h, _home) = demo_app(true);
    view_sweep_support::picture(&mut h, "ai", (2560.0, 1440.0));
    view_sweep_support::picture(&mut h, "ai", (1280.0, 1500.0));
    view_sweep_support::picture(&mut h, "ai", (480.0, 2600.0));
    states(&mut h, |h, name| {
        view_sweep_support::picture(h, name, (800.0, 1200.0));
        view_sweep_support::picture(h, name, (480.0, 1500.0));
    });
}

/// The application in demo mode on this view.
fn demo_app(render: bool) -> (view_sweep_support::H, common::Home) {
    let home = common::Home::new(true);
    let (mut init, _) = common::demo_init(&home);
    init.view = Some(hypsicare_app::nav::ViewId::AiAccess);
    init.scale = Some(hypsicare_app::theme::UiScale::Percent(100));
    let mut h = if render { view_sweep_support::picture_app(init) } else { common::settled(init) };
    for _ in 0..25 {
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(12));
    }
    (h, home)
}

/// Walks through every state the shared size sweep does not reach and calls `look` in each.
fn states(h: &mut view_sweep_support::H, mut look: impl FnMut(&mut view_sweep_support::H, &str)) {
    let go = |h: &mut view_sweep_support::H, label: &str| {
        view_sweep_support::resize(h, (1280.0, 3000.0), 100, hypsicare_app::theme::ThemePreference::Dark);
        h.get_by_label(label).click();
        for _ in 0..12 {
            h.run_steps(2);
            std::thread::sleep(Duration::from_millis(12));
        }
    };
    go(h, "Start sharing\u{2026}");
    look(h, "step1");
    go(h, "Next: expiry");
    look(h, "step2");
    go(h, "Next: redaction preview");
    look(h, "step3");
    go(h, "Next: confirm");
    look(h, "step4");
    go(h, "Cancel");
    for (tab, name) in [("Claude Code", "code"), ("Remote (HTTP)", "remote"), ("ChatGPT", "chatgpt")] {
        go(h, tab);
        look(h, name);
    }
}

#[test]
fn every_wizard_step_and_connect_tab_fits_every_size() {
    let (mut h, _home) = demo_app(false);
    view_sweep_support::sweep(&mut h, "start");
    states(&mut h, view_sweep_support::sweep);
}

#[test]
fn the_narrow_audit_list_shows_twenty_calls_and_more_when_asked() {
    let home = Home::new();
    let mut h = rig(view(), &home, false, (480.0, 3000.0));
    h.state_mut().reshow();
    assert!(pump(&mut h, |h| has(h, "Sharing is OFF")));
    let conn = connection(&home);
    for i in 0..25 {
        let (err, _) = call(&conn, 20 + i, "list_sessions", json!({}));
        assert!(err, "nothing is shared");
    }
    assert!(pump(&mut h, |h| has(h, "20 of 25 calls shown")), "{:?}", texts(&h));
    click(&mut h, "Show more");
    assert!(has(&h, "25 of 25 calls shown"), "{:?}", texts(&h));
    assert!(h.query_by_label("Show more").is_none());
}
