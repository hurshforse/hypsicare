//! Identifiers (metric ids, finding ids, keys) must not carry the machine's names, in any spelling an id gives
//! them. Metric ids come from `MetricId`'s opaque segments; ids recorded by earlier builds are covered by the
//! Redactor's identifier layer.

use hypsicare_core::{MetricId, RedactionContext, Redactor};

fn ctx() -> RedactionContext {
    RedactionContext::new()
        .with_username("PlantUser")
        .with_hostname("plant-host")
        .with_home_dir("/home/PlantUser")
        .with_serial("S4EWNX0M999999")
        .with_ssid("PlantedWifiNet")
}

const UUID_FOLDED: &str = "3f1d2c4b_1111_2222_3333_444455556666";

#[test]
fn short_hash_is_pinned() {
    // The algorithm is part of the recording format: ids written by one build are compared with another's.
    assert_eq!(hypsicare_core::fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(hypsicare_core::fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
    assert_eq!(MetricId::short_hash("a"), "296230c0");
    assert_eq!(MetricId::fs_segment("/home/alice"), "m7a1ae417");
}

#[test]
fn fs_segments_never_carry_the_mount_point() {
    assert_eq!(MetricId::fs_segment("/"), "root");
    for mp in ["/home/plantuser", "/run/media/plantuser/3f1d2c4b-1111-2222-3333-444455556666", "/mnt/PlantedWifiNet"] {
        let seg = MetricId::fs_segment(mp);
        assert_eq!(seg.len(), 9, "{seg}");
        assert!(seg.starts_with('m') && seg[1..].bytes().all(|b| b.is_ascii_hexdigit()), "{seg}");
    }
    // Raw input is hashed: `/a-b` and `/a_b` stay apart.
    assert_ne!(MetricId::fs_segment("/a-b"), MetricId::fs_segment("/a_b"));
    assert_eq!(MetricId::fs_segment("/x"), MetricId::fs_segment("/x"));
}

#[test]
fn net_segments_keep_kernel_names_and_hide_the_rest() {
    for plain in
        ["lo", "eth0", "wlan0", "enp4s0", "wlp3s0", "eno1", "ens3", "enp5s0f1", "docker0", "virbr0", "tun0", "wg0"]
    {
        assert_eq!(MetricId::net_segment(plain), plain);
    }
    for hidden in
        ["enx00e04c680123", "wlx0013ef123456", "alice-vpn", "PlantedWifiNet", "enx", "veth1a2b3c4", "br-0123456789ab"]
    {
        let seg = MetricId::net_segment(hidden);
        assert!(seg.starts_with("if") && seg.len() == 10, "{hidden} -> {seg}");
        assert!(!seg.contains("00e0") && !seg.contains("alice"));
    }
}

#[test]
fn block_segments_keep_kernel_names_and_hide_the_rest() {
    for plain in
        ["sda", "sdb2", "nvme0n1", "nvme0n1p3", "mmcblk0", "mmcblk0p1", "dm-0", "md127", "loop3", "zram0", "vda", "sr0"]
    {
        assert_eq!(MetricId::block_segment(plain), MetricId::sanitize_segment(plain));
    }
    assert_eq!(MetricId::block_segment("/dev/sda"), "sda");
    for hidden in [
        "ata-Samsung_SSD_860_EVO_1TB_S3Z9NB0K123456X",
        "/dev/disk/by-id/nvme-WDS100T3X0C_21345A800123",
        "my-backup-disk",
        "dm-name-alice-home",
    ] {
        let seg = MetricId::block_segment(hidden);
        assert!(seg.starts_with('d') && seg.len() == 9, "{hidden} -> {seg}");
    }
}

#[test]
fn label_segments_hide_identifier_like_names() {
    for plain in [
        "coretemp",
        "k10temp",
        "Package id 0",
        "Composite",
        "nct6798",
        "mt7921_phy0",
        "iwlwifi_1",
        "amdgpu",
        "0000:03:00.0",
    ] {
        assert_eq!(MetricId::label_segment(plain), MetricId::sanitize_segment(plain), "{plain}");
    }
    let long = "x".repeat(60);
    for hidden in ["hid-a4c138abcdef-battery", "ps_S4EWNX0M999999", long.as_str(), "00:1b:44:11:3a:b7"] {
        let seg = MetricId::label_segment(hidden);
        assert!(seg.starts_with('h') && seg.len() == 9, "{hidden} -> {seg}");
    }
}

#[test]
fn legacy_ids_are_rewritten_to_opaque_segments() {
    let r = |id: &str| MetricId::rewrite_legacy(id);
    assert_eq!(r("fs.root.used_pct"), None);
    assert_eq!(r("fs.boot_efi.total"), None);
    assert_eq!(r("fs.m0a1b2c3d.used"), None);
    assert_eq!(r("fs.m0a1b2c3d_2.used"), None);
    assert_eq!(
        r("fs.run_media_plantuser_games.used_pct"),
        Some(format!("fs.m{}.used_pct", MetricId::short_hash("run_media_plantuser_games")))
    );
    // sysctl names are not metric ids
    assert_eq!(r("fs.inotify.max_user_watches"), None);
    assert_eq!(r("fs.file-max"), None);
    assert_eq!(r("net.ipv4.tcp_syncookies"), None);
    assert_eq!(r("net.gateway.rtt"), None);
    assert_eq!(r("net.eth0.rx_bps"), None);
    assert!(r("net.enx00e04c680123.rx_bps").unwrap().starts_with("net.if"));
    assert_eq!(r("disk.nvme0n1.util"), None);
    assert_eq!(r("disk.dm_0.util"), None);
    assert!(r("disk.ata_samsung_ssd_860_evo_1tb_s3z9nb0k123456x.util").unwrap().starts_with("disk.d"));
    assert_eq!(r("hwmon.coretemp.package_id_0"), None);
    assert!(r("hwmon.hid_a4c138abcdef_battery.temp1").unwrap().starts_with("hwmon.h"));
    assert_eq!(r("cpu.total.util"), None);
}

#[test]
fn redactor_hides_names_folded_into_ids() {
    let red = Redactor::with_context(&ctx());
    let ids = [
        format!("fs.run_media_plantuser_{UUID_FOLDED}.used_pct"),
        "fs.home_plantuser.used_pct".to_string(),
        "fs.mnt_plantedwifinet_s4ewnx0m999999.used_pct".to_string(),
        "fan.s4ewnx0m999999_fan1".to_string(),
        "storage-io-error.plantedwifinet".to_string(),
        "net.plant_host.rx_bps".to_string(),
        "service.home-plantuser.mount".to_string(),
        "disk.aa_bb_cc_dd_ee_ff.util".to_string(),
    ];
    for id in &ids {
        let o = red.redact_id(id);
        for needle in [
            "plantuser",
            "plantedwifinet",
            "plant_host",
            "plant-host",
            "s4ewnx",
            "3f1d2c4b",
            "1111_2222",
            "aa_bb",
            "run_media",
        ] {
            assert!(!o.to_lowercase().contains(needle), "{id} -> {o} still has {needle}");
        }
        assert_eq!(red.redact_id(id), o, "stable");
        assert_eq!(red.redact_id(&o), o, "idempotent: {o}");
        // plain redact() reaches the same result for an id that stands in running text
        let t = red.redact(&format!("Metric `{id}` rose")).to_lowercase();
        assert!(!t.contains("plantuser") && !t.contains("plantedwifinet") && !t.contains("3f1d2c4b"), "{t}");
    }
}

#[test]
fn legacy_fs_ids_are_opaque_even_without_context() {
    let red = Redactor::new();
    let o = red.redact_id("fs.run_media_someone_games.used_pct");
    assert!(!o.contains("someone") && !o.contains("run_media"), "{o}");
    assert!(o.starts_with("fs.m") && o.ends_with(".used_pct"));
    let text = red.redact("disk nearly full: fs.home_someone.used_pct is 97 and fs.root.used_pct is 40");
    assert!(!text.contains("someone"), "{text}");
    assert!(text.contains("fs.root.used_pct"));
    // sysctl names in log text are untouched
    assert_eq!(red.redact("sysctl fs.inotify.max_user_watches = 8192"), "sysctl fs.inotify.max_user_watches = 8192");
}

#[test]
fn same_value_same_placeholder_in_text_and_ids() {
    let red = Redactor::with_context(&ctx());
    let text = red.redact("user PlantUser logged in").into_owned();
    let id = red.redact_id("fan.plantuser_fan1");
    let ph = text.split_whitespace().nth(1).unwrap();
    assert!(ph.starts_with("<user-"), "{text}");
    assert!(id.contains(ph), "{id} should reuse {ph}");
}

#[test]
fn ordinary_ids_are_untouched() {
    let red = Redactor::with_context(&ctx());
    for id in [
        "cpu.total.util",
        "gpu.0.vram.used",
        "disk.nvme0n1.read_bps",
        "net.enp4s0.rx_bps",
        "fs.root.total",
        "hwmon.k10temp.tctl",
    ] {
        assert_eq!(red.redact_id(id), id);
    }
}

#[test]
fn old_cpu_hwmon_ids_are_rewritten_and_finding_ids_are_found_inside() {
    let r = |id: &str| MetricId::rewrite_legacy(id);
    assert_eq!(r("cpu.hwmon.k10temp.tctl.temp"), None);
    let new = r("cpu.hwmon.k10temp.tdie_a4c138abcdef.temp").unwrap();
    assert!(new.starts_with("cpu.hwmon.k10temp.h") && !new.contains("a4c138"), "{new}");
    let red = Redactor::new();
    for text in [
        "thermal-ramp.hwmon.hid_a4c138abcdef_battery.temp1",
        "voltage-sag.hwmon.nvme_s4ewnx0m999999.in1",
        "fan-stopped.hwmon.hid_a4c138abcdef_fan.fan1",
        "thermal-ramp.cpu.hwmon.k10temp.tdie_a4c138abcdef.temp",
        "thermal-ramp.disk.dev_disk_by_id_ata_samsung_ssd_860_evo_1tb_s3z9nb0k123456x.smart.temp",
        "memory-pressure.hwmon.hid_a4c138abcdef_x.in1",
    ] {
        let o = red.redact(text).into_owned();
        let l = o.to_lowercase();
        for raw in ["a4c138", "s4ewnx", "s3z9nb", "samsung"] {
            assert!(!l.contains(raw), "{raw} survived in {o}");
        }
        assert!(o.split_once('.').is_some_and(|(p, _)| text.starts_with(p)), "prefix kept: {o}");
    }
}

#[test]
fn a_removable_volume_name_under_a_media_mount_never_survives() {
    let red = Redactor::with_context(&RedactionContext::new().with_username("plantuser"));
    for (line, raw) in [
        ("/run/media/plantuser/1A2B-3C4D used", "1A2B"),
        ("/run/media/plantuser/0A1B2C3D4E5F6789 used", "0A1B2C3D"),
        ("/media/plantuser/5E2A-1B3C size", "5E2A"),
        ("Mounted /dev/sdb1 at /run/media/someoneelse/1A2B-3C4D on behalf of uid 1000", "1A2B"),
        ("Cleaning up mount point /run/media/plantuser/1A2B-3C4D (device 8:17 is not mounted)", "1A2B"),
        ("/run/media/plantuser/Games used", "Games"),
        ("/run/media/plantuser/Games/steam/x", "Games"),
    ] {
        let o = red.redact(line).into_owned();
        assert!(!o.contains(raw) && !o.contains("plantuser") && !o.contains("someoneelse"), "{raw} survived: {o}");
    }
    // the rest of a line stays readable, and an unrelated `/media/` path is not a mount
    let o = red.redact("Mounted /dev/sdb1 at /run/media/plantuser/1A2B-3C4D on behalf of uid 1000").into_owned();
    assert!(o.starts_with("Mounted /dev/sdb1 at <home-") && o.ends_with("on behalf of uid 1000"), "{o}");
    assert_eq!(
        red.redact("see https://example.com/media/images/logo.png").as_ref(),
        "see https://example.com/media/images/logo.png"
    );
}

#[test]
fn one_host_is_one_placeholder_in_an_id_and_in_its_label() {
    let red = Redactor::with_context(&RedactionContext::new().with_hostname("plantedhost-7"));
    let id = red.redact("hwmon.plantedhost_7.temp2").into_owned();
    let label = red.redact("plantedhost-7 temp2").into_owned();
    let ph = |s: &str| s.split("<host-").nth(1).and_then(|t| t.split('>').next()).map(str::to_string);
    assert!(ph(&id).is_some() && ph(&id) == ph(&label), "{id} / {label}");
}
