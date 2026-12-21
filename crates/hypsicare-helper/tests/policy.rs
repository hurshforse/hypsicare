//! The polkit policy must be well-formed XML and match the verb classes the binary enforces.
#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::PathBuf;

use hypsicare_helper::args::Class;

fn policy_text() -> String {
    fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/org.hypsicare.helper.policy")).unwrap()
}

#[test]
fn policy_is_well_formed_and_complete() {
    let text = policy_text();
    let doc = roxmltree::Document::parse_with_options(
        &text,
        roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() },
    )
    .unwrap();
    let root = doc.root_element();
    assert_eq!(root.tag_name().name(), "policyconfig");
    let actions: Vec<_> = root.children().filter(|n| n.has_tag_name("action")).collect();
    assert_eq!(actions.len(), Class::EXE_NAMES.len());
    let mut paths = Vec::new();
    for a in &actions {
        let id = a.attribute("id").unwrap();
        assert!(id.starts_with("org.hypsicare.helper."), "{id}");
        let child = |n: &str| a.children().find(|c| c.has_tag_name(n)).unwrap_or_else(|| panic!("{id}: no <{n}>"));
        assert!(!child("description").text().unwrap().trim().is_empty());
        assert!(child("message").text().unwrap().trim().len() > 20);
        let d = child("defaults");
        for k in ["allow_any", "allow_inactive", "allow_active"] {
            let v = d.children().find(|c| c.has_tag_name(k)).unwrap().text().unwrap();
            assert_eq!(v, "auth_admin", "{id} {k}");
        }
        let exec = a
            .children()
            .filter(|c| c.has_tag_name("annotate"))
            .find(|c| c.attribute("key") == Some("org.freedesktop.policykit.exec.path"))
            .unwrap();
        assert!(
            !a.children().any(|c| c.attribute("key") == Some("org.freedesktop.policykit.exec.allow_gui")),
            "{id}: allow_gui would keep DISPLAY/XAUTHORITY for a root CLI helper"
        );
        paths.push(exec.text().unwrap().to_string());
    }
    for (name, _) in Class::EXE_NAMES {
        assert!(paths.contains(&format!("/usr/libexec/hypsicare/{name}")), "no action for {name}");
    }
    let mut dedup = paths.clone();
    dedup.sort();
    dedup.dedup();
    assert_eq!(dedup.len(), paths.len(), "exec paths must be unique so pkexec can pick one action");
}

#[test]
fn every_prompt_names_the_exact_command_and_has_no_placeholder_url() {
    let text = policy_text();
    assert!(!text.contains("example.invalid"), "placeholder URL must not ship");
    let doc = roxmltree::Document::parse_with_options(
        &text,
        roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() },
    )
    .unwrap();
    for a in doc.root_element().children().filter(|n| n.has_tag_name("action")) {
        let m = a.children().find(|c| c.has_tag_name("message")).unwrap().text().unwrap();
        assert!(
            m.contains("$(command_line)"),
            "{}: the prompt must show pkexec's command line",
            a.attribute("id").unwrap()
        );
    }
}

#[test]
fn class_executable_names_match_the_policy_paths() {
    for (name, class) in Class::EXE_NAMES {
        assert_eq!(class.exe_name(), name);
        assert!(policy_text().contains(&format!("{}/{name}", Class::LIBEXEC_DIR)));
    }
}

/// Release-gate finding 9: the root-level `service` verb (systemctl start/stop/enable/disable of any unit)
/// had no caller. It is gone from the binary, the policy and the packaging, and nothing may bring it back
/// without a deliberate change to this test.
#[test]
fn there_is_no_service_control_action_in_the_policy_or_the_packaging() {
    let text = policy_text();
    assert!(!text.contains("service-control") && !text.contains("hypsicare-helper-service"), "{text}");
    let doc = roxmltree::Document::parse_with_options(
        &text,
        roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() },
    )
    .unwrap();
    let ids: Vec<&str> =
        doc.root_element().children().filter(|n| n.has_tag_name("action")).filter_map(|n| n.attribute("id")).collect();
    assert_eq!(
        ids,
        ["org.hypsicare.helper.drive-read", "org.hypsicare.helper.drive-selftest", "org.hypsicare.helper.dmi-read"]
    );
    assert_eq!(Class::EXE_NAMES.len(), 3);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    for file in [
        "packaging/hypsicare.spec",
        "packaging/install.sh",
        "packaging/install-files.sh",
        "packaging/verify/install-test.sh",
        "crates/hypsicare-app/Cargo.toml",
    ] {
        let t = fs::read_to_string(root.join(file)).unwrap();
        assert!(
            !t.contains("helper-service") && !t.contains("dmi-read service"),
            "{file} still installs the service link"
        );
    }
}
