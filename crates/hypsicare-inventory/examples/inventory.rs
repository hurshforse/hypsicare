//! Prints this machine's inventory (read-only). Run with:
//!
//! ```text
//! env -u DISPLAY -u WAYLAND_DISPLAY cargo run -p hypsicare-inventory --example inventory [-- --json]
//! ```
//!
//! `--json` dumps the whole snapshot; otherwise a readable summary is printed. Nothing is written,
//! no service is started, no display is contacted, and no privileged command is run.

use hypsicare_core::{CancelToken, Reading, SysRoot};
use hypsicare_inventory::InventoryCollector;
use std::fmt::Display;

fn show<T: Display>(label: &str, r: &Reading<T>) {
    match r {
        Reading::Value(v) => println!("  {label:<26} {v}"),
        Reading::Unavailable(m) => println!("  {label:<26} <{m}>"),
    }
}

fn gib(r: &Reading<u64>) -> Reading<String> {
    r.clone().map(|b| format!("{:.1} GiB", b as f64 / (1024.0 * 1024.0 * 1024.0)))
}

fn mhz(r: &Reading<u32>) -> Reading<String> {
    r.clone().map(|m| format!("{:.1} GT/s", f64::from(m) / 1000.0))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let collector = InventoryCollector::new(&SysRoot::real());
    let started = std::time::Instant::now();
    let snap = collector.snapshot(&CancelToken::new())?;
    let took = started.elapsed();
    if std::env::args().any(|a| a == "--json") {
        println!("{}", snap.to_json_pretty()?);
        return Ok(());
    }
    let s = &snap.sections;
    println!("snapshot {} (collected in {took:.2?}, schema {})", snap.id(), snap.schema_version);
    println!("\n[host]");
    show("kernel", &snap.host.kernel_release);
    show("os", &snap.host.os_pretty_name);

    println!("\n[cpu]");
    show("model", &s.cpu.model_name);
    show("vendor", &s.cpu.vendor);
    show("family", &s.cpu.family);
    show("model number", &s.cpu.model);
    show("stepping", &s.cpu.stepping);
    show("microcode", &s.cpu.microcode);
    show("sockets", &s.cpu.sockets);
    show("physical cores", &s.cpu.physical_cores);
    show("threads", &s.cpu.threads);
    show("smt active", &s.cpu.smt_active);
    show("freq max (kHz)", &s.cpu.freq_max_khz);
    show("freq min (kHz)", &s.cpu.freq_min_khz);
    if let Reading::Value(c) = &s.cpu.caches {
        for c in c {
            println!(
                "  cache {:<8} {:>10} bytes  shared {}",
                c.name,
                c.size_bytes.value().map_or("?".to_string(), ToString::to_string),
                c.shared_cpus.value().map_or("?", String::as_str)
            );
        }
    }
    show("flags of interest", &s.cpu.flags_of_interest.clone().map(|f| f.join(" ")));
    match &s.cpu.hybrid {
        Reading::Value(h) => println!("  hybrid P={:?} E={:?}", h.performance_cpus, h.efficiency_cpus),
        Reading::Unavailable(m) => println!("  hybrid                     <{m}>"),
    }

    println!("\n[memory]");
    show("total", &gib(&s.memory.total_bytes));
    show("swap", &gib(&s.memory.swap_total_bytes));
    show("slots", &s.memory.slots_total);
    match &s.memory.modules {
        Reading::Value(m) => {
            for m in m {
                println!("  module {} {:?} {:?}", m.slot, m.size_bytes, m.mem_type);
            }
        }
        Reading::Unavailable(m) => println!("  modules                    <{m}>"),
    }
    match &s.memory.edac {
        Reading::Value(e) => println!("  edac controllers: {}", e.len()),
        Reading::Unavailable(m) => println!("  edac                       <{m}>"),
    }
    match &s.memory.spd {
        Reading::Value(e) => println!("  spd devices: {}", e.len()),
        Reading::Unavailable(m) => println!("  spd                        <{m}>"),
    }

    println!("\n[board / bios]");
    show("vendor", &s.board.system_vendor);
    show("product", &s.board.product_name);
    show("board", &s.board.board_name);
    show("board serial", &s.board.board_serial);
    show("chassis", &s.board.chassis_type);
    show("bios vendor", &s.bios.vendor);
    show("bios version", &s.bios.version);
    show("bios date", &s.bios.date);
    println!("  firmware mode              {:?}", s.bios.firmware_mode);
    println!("  secure boot                {:?}", s.bios.secure_boot);
    match &s.firmware {
        Reading::Value(f) => println!("  fwupd devices: {}", f.len()),
        Reading::Unavailable(m) => println!("  fwupd                      <{m}>"),
    }

    println!("\n[gpus]");
    match &s.gpus {
        Reading::Value(gpus) => {
            for g in gpus {
                println!("  {}  {:?} / {:?}", g.pci_address, g.vendor_name, g.device_name);
                show("  model", &g.model);
                show("  vram", &gib(&g.vram_total_bytes));
                show("  vbios", &g.vbios_version);
                show("  drm card", &g.drm_card);
                let d = &g.driver;
                show("  kernel driver", &d.kernel_driver);
                show("  module version", &d.module_version);
                show("  srcversion", &d.module_srcversion);
                show("  in-tree", &d.in_tree);
                show("  module taint", &d.module_taint);
                println!("    nvidia flavour           {:?}", d.nvidia_flavor);
                show("  nvidia driver (procfs)", &d.nvidia_driver_version);
                show("  nvidia driver (nvml)", &d.nvml_driver_version);
                show("  mesa", &d.mesa_version);
                match &d.vulkan {
                    Reading::Value(v) => println!(
                        "    vulkan                   {:?} {:?} api {:?} conformance {:?}",
                        v.driver_name, v.driver_info, v.api_version, v.conformance_version
                    ),
                    Reading::Unavailable(m) => println!("    vulkan                   <{m}>"),
                }
                show("  package", &d.package);
                show("  cmdline params", &d.cmdline_params.clone().map(|p| p.join(" ")));
                show("  opengl renderer", &d.opengl_renderer);
                show("  package version", &d.package_version);
                show("  candidate version", &d.candidate_version);
                show("  update available", &d.update_available.clone().map(|b| b.to_string()));
                show("  update basis", &d.update_note);
                show("  last module load", &d.last_module_load.clone().map(|e| format!("{} at {}", e.what, e.wall_ms)));
                show(
                    "  last reset",
                    &d.last_reset.clone().map(|e| format!("{} at {}: {}", e.what, e.wall_ms, e.message)),
                );
                // PCIe link of the GPU.
                if let Reading::Value(devs) = &s.pci_devices
                    && let Some(dev) = devs.iter().find(|p| p.address == g.pci_address)
                    && let Reading::Value(l) = &dev.link
                {
                    println!(
                        "    pcie link                now {} x{}  max {} x{}  upstream {} max {} x{}  degraded={:?}",
                        mhz(&l.current_speed_mts).value().map_or("?".into(), Clone::clone),
                        l.current_width.value().map_or("?".into(), ToString::to_string),
                        mhz(&l.max_speed_mts).value().map_or("?".into(), Clone::clone),
                        l.max_width.value().map_or("?".into(), ToString::to_string),
                        l.upstream_port.value().map_or("?", String::as_str),
                        mhz(&l.upstream_max_speed_mts).value().map_or("?".into(), Clone::clone),
                        l.upstream_max_width.value().map_or("?".into(), ToString::to_string),
                        l.degraded.value()
                    );
                    if let Some(n) = l.note.value() {
                        println!("    note                     {n}");
                    }
                }
            }
        }
        Reading::Unavailable(m) => println!("  <{m}>"),
    }

    println!("\n[pci] ({} devices)", s.pci_devices.value().map_or(0, Vec::len));
    if let Reading::Value(devs) = &s.pci_devices {
        for d in devs.iter().take(60) {
            let link = match &d.link {
                Reading::Value(l) => format!(
                    "link {}x{} (max {}x{}) degraded={:?}",
                    l.current_speed_mts.value().map_or("?".into(), |v| format!("{:.1}", f64::from(*v) / 1000.0)),
                    l.current_width.value().map_or("?".into(), ToString::to_string),
                    l.max_speed_mts.value().map_or("?".into(), |v| format!("{:.1}", f64::from(*v) / 1000.0)),
                    l.max_width.value().map_or("?".into(), ToString::to_string),
                    l.degraded.value()
                ),
                Reading::Unavailable(_) => "link n/a".into(),
            };
            println!(
                "  {} {:<28} drv={:<14} {}",
                d.address,
                d.class_name.value().map_or("?", String::as_str),
                d.driver.value().map_or("-", String::as_str),
                link
            );
        }
    }

    println!("\n[drives]");
    match &s.drives {
        Reading::Value(ds) => {
            for d in ds {
                println!(
                    "  {} model={:?} serial={:?} fw={:?} size={:?} rotational={:?} transport={:?} lbs={:?} pbs={:?}",
                    d.name,
                    d.model.value(),
                    d.serial.value(),
                    d.firmware_rev.value(),
                    d.size_bytes.value(),
                    d.rotational.value(),
                    d.transport.value(),
                    d.logical_block_size.value(),
                    d.physical_block_size.value()
                );
            }
        }
        Reading::Unavailable(m) => println!("  <{m}>"),
    }

    println!("\n[network]");
    match &s.network {
        Reading::Value(ns) => {
            for n in ns {
                println!(
                    "  {} kind={:?} driver={:?} bus={:?}@{:?} speed={:?} supported={:?} drv_ver={:?} fw={:?}",
                    n.name,
                    n.kind.value(),
                    n.driver.value(),
                    n.bus.value(),
                    n.bus_address.value(),
                    n.current_speed_mbps.value(),
                    n.supported_speeds_mbps.value(),
                    n.driver_version.value(),
                    n.firmware_version.value()
                );
            }
        }
        Reading::Unavailable(m) => println!("  <{m}>"),
    }

    println!("\n[usb] ({} devices)", s.usb.value().map_or(0, Vec::len));
    if let Reading::Value(us) = &s.usb {
        for u in us {
            println!(
                "  {:<8} {:?}:{:?} {:?} {:?} speed={:?}",
                u.bus_id,
                u.vendor_id.value(),
                u.product_id.value(),
                u.manufacturer.value(),
                u.product.value(),
                u.speed_mbps.value()
            );
        }
    }

    println!("\n[kernel / os]");
    show("release", &s.kernel.release);
    show("cmdline", &s.kernel.cmdline);
    show("taint mask", &s.kernel.taint_mask);
    if let Reading::Value(t) = &s.kernel.taint_flags {
        for f in t {
            println!("    taint bit {:>2} {}  {}", f.bit, f.letter, f.description);
        }
    }
    show("lockdown", &s.kernel.lockdown);
    show("distro", &s.os.distro.pretty_name);
    show("distro id", &s.os.distro.id);
    println!("  display server             {:?}", s.os.display.server);
    println!("  init system                {:?}", s.os.init);
    let mods = s.modules.value().map_or(0, Vec::len);
    println!("  loaded modules: {mods}");
    if let Reading::Value(ms) = &s.modules {
        for m in ms.iter().filter(|m| m.name.starts_with("nvidia") || m.in_tree.value() == Some(&false)) {
            println!(
                "    {} version={:?} srcversion={:?} in_tree={:?} taint={:?}",
                m.name,
                m.version.value(),
                m.srcversion.value(),
                m.in_tree.value(),
                m.taint.value()
            );
        }
    }
    Ok(())
}
