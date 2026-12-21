//! The GPU driver block beyond the version: the owning package, whether an update is available and when the
//! driver was last reset. One type ([`DriverFacts`]) is shown in three places: Hardware > GPU > Driver, the
//! Overview GPU card and the Moose Bench driver line. Each reaches it through its own provider
//! (`HardwareProvider::driver_facts`, `DataSource::gpu_driver_facts` and, for the cards, `Services`), never
//! by reading the inventory itself.
//!
//! All three come from `hypsicare-inventory`'s GPU driver block (the owning package, the cached-metadata
//! update answer and the newest reset line of the kernel log). A fact the inventory could not read keeps its
//! own state and reason; nothing here turns a missing fact into a value.

use hypsicare_core::{Missing, Reading};
use hypsicare_inventory::Gpu;
use hypsicare_inventory::gpu::DriverEvent;

/// Package, available update and last reset of one GPU's driver, each a reading.
#[derive(Debug, Clone, PartialEq)]
pub struct DriverFacts {
    /// The distribution package that owns the kernel module.
    pub package: Reading<String>,
    /// Whether the repositories hold a newer driver.
    pub update_available: Reading<bool>,
    /// When the driver was last reset (a GPU reset, `Xid`, ring timeout), as a UTC date and time.
    pub last_reset: Reading<String>,
}

impl DriverFacts {
    /// The facts the inventory holds for `gpu`.
    #[must_use]
    pub fn from_gpu(gpu: &Gpu) -> Self {
        Self {
            package: gpu.driver.package.clone(),
            update_available: gpu.driver.update_available.clone(),
            last_reset: last_driver_reset(gpu),
        }
    }

    /// Nothing is known yet: every fact is "waiting" (the lookup is still running).
    #[must_use]
    pub fn waiting() -> Self {
        Self {
            package: Reading::not_sampled(),
            update_available: Reading::not_sampled(),
            last_reset: Reading::not_sampled(),
        }
    }

    /// Every fact is missing for the same reason.
    #[must_use]
    pub fn missing(why: &Missing) -> Self {
        Self {
            package: Reading::Unavailable(why.clone()),
            update_available: Reading::Unavailable(why.clone()),
            last_reset: Reading::Unavailable(why.clone()),
        }
    }
}

/// When the driver of `gpu` was last reset, as a line: the UTC date and time, what happened and, when it
/// was in the boot before this one, that. The reading keeps the inventory's state when there is no such
/// event (not present, or no log access).
#[must_use]
pub fn last_driver_reset(gpu: &Gpu) -> Reading<String> {
    gpu.driver.last_reset.clone().map(|e| reset_line(&e))
}

/// One line for a reset event (see [`last_driver_reset`]).
pub(crate) fn reset_line(e: &DriverEvent) -> String {
    let when = crate::units::format_utc_datetime(e.wall_ms);
    let what = crate::widgets::sanitize_inline(&e.what, 80);
    // the boot comes before the (possibly long) description: a card clips the end of the line
    if e.previous_boot {
        format!("{when} UTC (previous boot) \u{b7} {what}")
    } else {
        format!("{when} UTC \u{b7} {what}")
    }
}

/// The short form of a [`reset_line`] for a narrow place (the Overview card): `12-17 18:21 \u{b7} previous
/// boot`. A line this function does not recognise is returned as it is.
#[must_use]
pub fn reset_compact(line: &str) -> String {
    // `YYYY-MM-DD HH:MM:SS UTC ...`
    let day = line
        .get(..19)
        .filter(|s| s.as_bytes().get(4) == Some(&b'-') && s.as_bytes().get(13) == Some(&b':'))
        .and_then(|s| s.get(5..16));
    let Some(day) = day else { return line.to_string() };
    let boot = if line.contains("(previous boot)") { "prev. boot" } else { "this boot" };
    format!("{day} \u{b7} {boot}")
}

/// `update_available` as text for a row that shows strings (the Overview card): the readings keep their
/// state, a value says what it means.
#[must_use]
pub fn update_text(r: &Reading<bool>) -> Reading<String> {
    r.clone().map(|b| if b { "an update is available".to_string() } else { "up to date".to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(previous_boot: bool, what: &str) -> DriverEvent {
        DriverEvent {
            kind: hypsicare_inventory::gpu::DriverEventKind::Reset,
            what: what.into(),
            wall_ms: 1_800_000_000_000,
            message: "NVRM: Xid 79".into(),
            origin_kind: "journal".into(),
            origin_locator: "c".into(),
            previous_boot,
        }
    }

    fn demo_gpu() -> Gpu {
        let snap =
            hypsicare_inventory::InventorySnapshot::from_json_str(include_str!("views/hardware/demo_inventory.json"))
                .expect("the demo machine parses");
        snap.sections.gpus.value().and_then(|v| v.first().cloned()).expect("the demo machine has a GPU")
    }

    #[test]
    fn the_compact_reset_keeps_the_day_and_the_boot_and_leaves_unknown_lines_alone() {
        let prev = reset_line(&event(true, "Xid 79"));
        let now = reset_line(&event(false, "Xid 79"));
        assert_eq!(reset_compact(&prev), "01-15 08:00 \u{b7} prev. boot");
        assert!(reset_compact(&now).ends_with("this boot"), "{}", reset_compact(&now));
        assert!(reset_compact(&prev).chars().count() <= 24, "it must fit a card: {}", reset_compact(&prev));
        assert_eq!(reset_compact("no such thing"), "no such thing");
        assert_eq!(reset_compact(""), "");
        assert_eq!(
            reset_compact("\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}"),
            "\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}"
        );
    }

    #[test]
    fn a_reset_event_becomes_a_dated_line_and_says_when_it_was_the_previous_boot() {
        let mut g = demo_gpu();
        g.driver.last_reset = Reading::Value(event(false, "NVIDIA Xid error"));
        let now = last_driver_reset(&g);
        let line = now.value().expect("a value");
        assert!(line.contains("UTC") && line.contains("NVIDIA Xid error") && !line.contains("previous boot"), "{line}");
        g.driver.last_reset = Reading::Value(event(true, "NVIDIA Xid error"));
        assert!(last_driver_reset(&g).value().expect("a value").contains("(previous boot)"));
    }

    #[test]
    fn a_missing_reset_keeps_its_state_and_reason() {
        let mut g = demo_gpu();
        g.driver.last_reset = Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "no reset in the log");
        let r = last_driver_reset(&g);
        let m = r.missing_reason().expect("unavailable");
        assert_eq!(m.kind, hypsicare_core::Unavailable::NotPresent);
        assert!(m.detail.contains("no reset"));
    }

    #[test]
    fn update_text_keeps_the_state_of_a_missing_value() {
        assert_eq!(update_text(&Reading::Value(true)), Reading::Value("an update is available".to_string()));
        assert_eq!(update_text(&Reading::Value(false)), Reading::Value("up to date".to_string()));
        let missing = Reading::<bool>::Unavailable(Missing::unsupported("x"));
        assert!(update_text(&missing).missing_reason().is_some(), "never turned into a value");
    }

    #[test]
    fn waiting_is_waiting_not_a_value() {
        let w = DriverFacts::waiting();
        for r in [w.package.missing_reason(), w.update_available.missing_reason(), w.last_reset.missing_reason()] {
            assert_eq!(r.map(|m| m.kind), Some(hypsicare_core::Unavailable::NotSampled));
        }
    }
}
