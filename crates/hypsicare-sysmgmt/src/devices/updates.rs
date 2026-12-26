//! Distribution package ownership and update availability for driver modules.
//!
//! Everything is read-only and goes through a `CommandRunner` with strict argv: the owning package is found
//! with `rpm -qf`, `dpkg -S` or `pacman -Qo`; updates are checked from *locally cached* repository metadata
//! (`dnf --cacheonly check-update`, `apt-cache policy`, `pacman -Qu`), so nothing touches the network and
//! nothing needs privileges. `dnf` and `pacman` are asked for the whole list, which answers for every package:
//! run them through [`super::PackageAnswers`] to ask only once. Because the cache can be stale, a positive answer
//! is reported with that caveat and anything uncertain is `Unavailable`, never a guess.

use crate::common::{valid_abs_path, valid_package_name};
use hypsicare_core::{CommandOutput, CommandRunner, CommandSpec, Missing, Reading, Unavailable};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Package manager family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PackageManager {
    /// rpm with dnf.
    Rpm,
    /// dpkg with apt.
    Dpkg,
    /// pacman.
    Pacman,
}

impl PackageManager {
    /// Lowercase name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Rpm => "rpm/dnf",
            Self::Dpkg => "dpkg/apt",
            Self::Pacman => "pacman",
        }
    }
}

/// Update state of a package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateStatus {
    /// The cached metadata lists a newer version.
    Available {
        /// The newer version string.
        version: String,
    },
    /// The cached metadata lists nothing newer.
    UpToDate,
}

/// Package information for one module file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PackageUpdateInfo {
    /// The module the file belongs to.
    pub module: String,
    /// Module file path that was queried.
    pub file: String,
    /// Which tooling answered.
    pub manager: Option<PackageManager>,
    /// Owning package name.
    pub package: Reading<String>,
    /// Installed version.
    pub installed: Reading<String>,
    /// Update state from cached metadata.
    pub update: Reading<UpdateStatus>,
    /// The package is the kernel itself (an "update" means a new kernel, not a new driver).
    pub is_kernel_package: bool,
}

fn run(runner: &dyn CommandRunner, program: &str, args: &[&str], secs: u64) -> Result<CommandOutput, Missing> {
    let spec = CommandSpec::new(program, args.iter().map(|a| (*a).to_string()))
        .timeout(Duration::from_secs(secs))
        .output_cap(1024 * 1024);
    let out = runner.run(&spec)?;
    if out.timed_out {
        return Err(Missing::error(format!("{program} timed out")));
    }
    Ok(out)
}

fn first_line(s: &str) -> &str {
    s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim()
}

fn is_kernel_package(name: &str) -> bool {
    name == "kernel"
        || name.starts_with("kernel-")
        || name.starts_with("linux-image")
        || name.starts_with("linux-modules")
        || name == "linux"
        || name.starts_with("linux-lts")
        || name.starts_with("linux-zen")
        || name.starts_with("linux-hardened")
        || name.starts_with("linux-headers")
}

/// Installed version and update state of a package that is already known by name.
#[derive(Debug, Clone, PartialEq)]
pub struct PackageVersions {
    /// Installed version (`VERSION-RELEASE` for rpm, the dpkg version, the pacman version).
    pub installed: Reading<String>,
    /// Update state from the locally cached repository metadata.
    pub update: Reading<UpdateStatus>,
    /// The package is the kernel itself (an "update" means a new kernel, not a new driver).
    pub is_kernel_package: bool,
}

/// Installed version and cached-metadata update state of package `pkg` under `mgr`.
///
/// Read-only and offline: `rpm -q`, `dpkg-query`, `pacman -Q` for the installed version, and for the update
/// `dnf --cacheonly check-update`, `apt-cache policy` or `pacman -Qu`, which read the local metadata only (a
/// missing or stale cache is reported as `Unavailable` with that reason, never refreshed). `pkg` must be a plain
/// package name; anything else is refused without running a command.
#[must_use]
pub fn package_versions(runner: &dyn CommandRunner, mgr: PackageManager, pkg: &str) -> PackageVersions {
    if !valid_package_name(pkg) {
        let m = Missing::error("not a plain package name; not passing it to a package tool");
        return PackageVersions {
            installed: Reading::Unavailable(m.clone()),
            update: Reading::Unavailable(m),
            is_kernel_package: false,
        };
    }
    let is_kernel_package = is_kernel_package(pkg);
    let (installed, update) = match mgr {
        PackageManager::Rpm => {
            let installed =
                match run(runner, "rpm", &["-q", "--queryformat", "%{VERSION}-%{RELEASE}\\n", "--", pkg], 10) {
                    Ok(o) if o.exit.success() && !first_line(&o.stdout_lossy()).is_empty() => {
                        Reading::Value(first_line(&o.stdout_lossy()).to_string())
                    }
                    Ok(_) => Reading::missing_with(Unavailable::Error, "rpm -q returned no version"),
                    Err(m) => Reading::Unavailable(m),
                };
            (installed, dnf_update(runner, pkg))
        }
        PackageManager::Dpkg => (dpkg_installed(runner, pkg), apt_update(runner, pkg)),
        PackageManager::Pacman => (pacman_installed(runner, pkg), pacman_update(runner, pkg)),
    };
    PackageVersions { installed, update, is_kernel_package }
}

fn dpkg_installed(runner: &dyn CommandRunner, pkg: &str) -> Reading<String> {
    match run(runner, "dpkg-query", &["-W", "-f=${Version}\\n", "--", pkg], 10) {
        Ok(o) if o.exit.success() && !first_line(&o.stdout_lossy()).is_empty() => {
            Reading::Value(first_line(&o.stdout_lossy()).to_string())
        }
        Ok(_) => Reading::missing_with(Unavailable::Error, "dpkg-query returned no version"),
        Err(m) => Reading::Unavailable(m),
    }
}

fn pacman_installed(runner: &dyn CommandRunner, pkg: &str) -> Reading<String> {
    match run(runner, "pacman", &["-Q", "--", pkg], 10) {
        Ok(o) if o.exit.success() => first_line(&o.stdout_lossy()).split_whitespace().nth(1).map_or_else(
            || Reading::missing_with(Unavailable::Error, "unexpected pacman -Q output"),
            |v| Reading::Value(v.to_string()),
        ),
        Ok(_) => Reading::missing_with(Unavailable::Error, "pacman -Q failed"),
        Err(m) => Reading::Unavailable(m),
    }
}

/// Finds the owner of `file` and whether the repositories offer a newer version.
#[must_use]
pub fn check_package_update(runner: &dyn CommandRunner, module: &str, file: &str) -> PackageUpdateInfo {
    let mut info = PackageUpdateInfo {
        module: module.to_string(),
        file: file.to_string(),
        manager: None,
        package: Reading::missing_with(Unavailable::NotSampled, "not queried"),
        installed: Reading::missing_with(Unavailable::NotSampled, "not queried"),
        update: Reading::missing_with(Unavailable::NotSampled, "not queried"),
        is_kernel_package: false,
    };
    if !valid_abs_path(file) {
        let m = Missing::error("module file path is not a plain absolute path; not passing it to a package tool");
        info.package = Reading::Unavailable(m.clone());
        info.installed = Reading::Unavailable(m.clone());
        info.update = Reading::Unavailable(m);
        return info;
    }
    // Ownership: first tool that exists decides the family.
    let mut absent = Vec::new();
    let owner: Option<(PackageManager, String, Option<String>)> = {
        let mut found = None;
        match run(runner, "rpm", &["-qf", "--queryformat", "%{NAME}\\t%{VERSION}-%{RELEASE}\\n", "--", file], 10) {
            Ok(o) if o.exit.success() => {
                let l = first_line(&o.stdout_lossy()).to_string();
                if let Some((n, v)) = l.split_once('\t') {
                    found = Some((PackageManager::Rpm, n.to_string(), Some(v.to_string())));
                } else {
                    info.package = Reading::missing_with(Unavailable::Error, "unexpected rpm output");
                }
            }
            Ok(o) => {
                info.manager = Some(PackageManager::Rpm);
                info.package =
                    Reading::missing_with(Unavailable::NotPresent, format!("rpm: {}", first_line(&o.stdout_lossy())));
                info.installed = Reading::missing_with(Unavailable::NotPresent, "no owning package");
            }
            Err(m) if m.kind == Unavailable::ServiceAbsent => absent.push("rpm"),
            Err(m) => info.package = Reading::Unavailable(m),
        }
        if found.is_none() && info.manager.is_none() && absent.contains(&"rpm") {
            match run(runner, "dpkg", &["-S", "--", file], 10) {
                Ok(o) if o.exit.success() => {
                    let l = first_line(&o.stdout_lossy()).to_string();
                    if let Some((pkgs, _)) = l.split_once(": ") {
                        let pkg =
                            pkgs.split(',').next().unwrap_or("").trim().split(':').next().unwrap_or("").to_string();
                        found = Some((PackageManager::Dpkg, pkg, None));
                    }
                }
                Ok(_) => {
                    info.manager = Some(PackageManager::Dpkg);
                    info.package = Reading::missing_with(Unavailable::NotPresent, "dpkg: no package owns this file");
                }
                Err(m) if m.kind == Unavailable::ServiceAbsent => absent.push("dpkg"),
                Err(m) => info.package = Reading::Unavailable(m),
            }
        }
        if found.is_none() && info.manager.is_none() && absent.contains(&"dpkg") {
            match run(runner, "pacman", &["-Qo", "-q", "--", file], 10) {
                Ok(o) if o.exit.success() => {
                    found = Some((PackageManager::Pacman, first_line(&o.stdout_lossy()).to_string(), None))
                }
                Ok(_) => {
                    info.manager = Some(PackageManager::Pacman);
                    info.package = Reading::missing_with(Unavailable::NotPresent, "pacman: no package owns this file");
                }
                Err(m) if m.kind == Unavailable::ServiceAbsent => absent.push("pacman"),
                Err(m) => info.package = Reading::Unavailable(m),
            }
        }
        found
    };
    let Some((mgr, pkg, installed)) = owner else {
        if absent.len() == 3 {
            let m = Missing::service_absent("none of rpm, dpkg or pacman is installed");
            info.package = Reading::Unavailable(m.clone());
            info.installed = Reading::Unavailable(m.clone());
            info.update = Reading::Unavailable(m);
        } else {
            let m = info.package.missing_reason().cloned().unwrap_or_else(|| Missing::error("package owner unknown"));
            info.installed = Reading::Unavailable(m.clone());
            info.update = Reading::Unavailable(m);
        }
        return info;
    };
    info.manager = Some(mgr);
    if !valid_package_name(&pkg) {
        let m = Missing::error("package manager returned a name that is not a plain package name");
        info.package = Reading::Unavailable(m.clone());
        info.installed = Reading::Unavailable(m.clone());
        info.update = Reading::Unavailable(m);
        return info;
    }
    info.is_kernel_package = is_kernel_package(&pkg);
    info.package = Reading::Value(pkg.clone());
    match mgr {
        PackageManager::Rpm => {
            info.installed =
                installed.map_or_else(|| Reading::missing_with(Unavailable::Error, "no version"), Reading::Value);
            info.update = dnf_update(runner, &pkg);
        }
        PackageManager::Dpkg => {
            info.installed = dpkg_installed(runner, &pkg);
            info.update = apt_update(runner, &pkg);
        }
        PackageManager::Pacman => {
            info.installed = pacman_installed(runner, &pkg);
            info.update = pacman_update(runner, &pkg);
        }
    }
    info
}

/// Update state of `pkg` from the whole list of available updates: the question names no package, so its answer
/// serves every package and has to be asked once only (see [`super::PackageAnswers`]).
fn dnf_update(runner: &dyn CommandRunner, pkg: &str) -> Reading<UpdateStatus> {
    // Exit codes of `dnf check-update`: 0 nothing, 100 updates available, 1 error.
    match run(runner, "dnf", &["--quiet", "--cacheonly", "check-update"], 30) {
        Ok(o) if o.stdout_truncated || o.output_incomplete => {
            Reading::missing_with(Unavailable::Error, "the dnf update list was cut short; not guessing")
        }
        Ok(o) => match o.exit.code {
            Some(0) => Reading::Value(UpdateStatus::UpToDate),
            Some(100) => dnf_listed(&o.stdout_lossy(), pkg),
            _ => Reading::missing_with(
                Unavailable::Error,
                format!(
                    "dnf check-update failed (is the metadata cache present?): {}",
                    first_line(&o.stderr_lossy()).chars().take(120).collect::<String>()
                ),
            ),
        },
        Err(m) => Reading::Unavailable(m),
    }
}

/// `pkg` in the output of `dnf check-update`: `name.arch  version  repository` lines, then possibly a section of
/// obsoleted packages, which are not updates. A package that is not listed is up to date, but only when the list
/// was understood and names the package nowhere else.
fn dnf_listed(text: &str, pkg: &str) -> Reading<UpdateStatus> {
    let name = |t: &str| t.rsplit_once('.').map(|(n, _arch)| n.to_string());
    let version = |v: &str| {
        v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+' | b':' | b'~' | b'^'))
    };
    let mut understood = false;
    // dnf 4 puts a long name on a line of its own and the rest on the next one
    let mut wrapped: Option<String> = None;
    for l in text.lines() {
        if l.trim_start().to_ascii_lowercase().starts_with("obsoleting") {
            understood = true;
            break;
        }
        let tokens: Vec<&str> = l.split_whitespace().collect();
        let row = match (tokens.as_slice(), wrapped.take()) {
            ([ver, _repo], Some(n)) => Some((n, *ver)),
            ([name_arch, ver, _repo], _) => name(name_arch).map(|n| (n, *ver)),
            ([name_arch], _) => {
                wrapped = name(name_arch);
                None
            }
            _ => None,
        };
        let Some((n, ver)) = row.filter(|(_, v)| version(v)) else { continue };
        understood = true;
        if n == pkg {
            return Reading::Value(UpdateStatus::Available { version: ver.to_string() });
        }
    }
    if !understood {
        Reading::missing_with(
            Unavailable::Error,
            "dnf reported updates in a form that was not recognised; not guessing",
        )
    } else if text.split_whitespace().filter_map(name).any(|n| n == pkg) {
        Reading::missing_with(Unavailable::Error, "dnf names this package, but not as an update; not guessing")
    } else {
        Reading::Value(UpdateStatus::UpToDate)
    }
}

fn apt_update(runner: &dyn CommandRunner, pkg: &str) -> Reading<UpdateStatus> {
    match run(runner, "apt-cache", &["policy", "--", pkg], 15) {
        Ok(o) if o.exit.success() => {
            let t = o.stdout_lossy();
            let field = |k: &str| t.lines().find_map(|l| l.trim().strip_prefix(k)).map(|v| v.trim().to_string());
            match (field("Installed:"), field("Candidate:")) {
                (Some(i), Some(c)) if c != "(none)" && i != "(none)" => {
                    if i == c {
                        Reading::Value(UpdateStatus::UpToDate)
                    } else {
                        // "Candidate differs from Installed" also happens for a downgrade (a pinned or older
                        // repository), so the order is decided by dpkg itself, never guessed.
                        match dpkg_is_newer(runner, &c, &i) {
                            Ok(true) => Reading::Value(UpdateStatus::Available { version: c }),
                            Ok(false) => Reading::Value(UpdateStatus::UpToDate),
                            Err(m) => Reading::Unavailable(m),
                        }
                    }
                }
                _ => Reading::missing_with(Unavailable::Error, "apt-cache policy gave no installed/candidate pair"),
            }
        }
        Ok(_) => Reading::missing_with(Unavailable::Error, "apt-cache policy failed"),
        Err(m) => Reading::Unavailable(m),
    }
}

/// `dpkg --compare-versions <candidate> gt <installed>`: `Ok(true)` when the candidate is strictly newer.
/// The two versions come from `apt-cache` output, so they are checked against the Debian version grammar's
/// characters (and may not start with `-`) before they become arguments.
fn dpkg_is_newer(runner: &dyn CommandRunner, candidate: &str, installed: &str) -> Result<bool, Missing> {
    let ok = |v: &str| {
        !v.is_empty()
            && v.len() <= 128
            && !v.starts_with('-')
            && v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'~' | b':' | b'-' | b'_'))
    };
    if !ok(candidate) || !ok(installed) {
        return Err(Missing::error("package version text is not a valid Debian version; order not determined"));
    }
    let out = run(runner, "dpkg", &["--compare-versions", candidate, "gt", installed], 10)?;
    match out.exit.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Missing::error("dpkg --compare-versions failed; version order not determined")),
    }
}

/// As [`dnf_update`]: the whole list of upgradable packages, `name old -> new` per line.
fn pacman_update(runner: &dyn CommandRunner, pkg: &str) -> Reading<UpdateStatus> {
    match run(runner, "pacman", &["-Qu"], 15) {
        Ok(o) if o.stdout_truncated || o.output_incomplete => {
            Reading::missing_with(Unavailable::Error, "the pacman update list was cut short; not guessing")
        }
        Ok(o) if o.exit.success() => {
            let text = o.stdout_lossy();
            for l in text.lines().filter(|l| !l.trim().is_empty()) {
                match l.split_whitespace().collect::<Vec<_>>().as_slice() {
                    [name, _old, "->", new, ..] if *name == pkg => {
                        return Reading::Value(UpdateStatus::Available { version: (*new).to_string() });
                    }
                    [_, _, "->", _, ..] => {}
                    _ => return Reading::missing_with(Unavailable::Error, "unexpected pacman -Qu output"),
                }
            }
            Reading::Value(UpdateStatus::UpToDate)
        }
        // `pacman -Qu` exits 1 with no output when nothing is upgradable, and with a message when it could not
        // tell; only the silent case is an "up to date".
        Ok(o) if o.exit.code == Some(1) && o.stderr.is_empty() && o.stdout.is_empty() => {
            Reading::Value(UpdateStatus::UpToDate)
        }
        Ok(_) => Reading::missing_with(Unavailable::Error, "pacman -Qu failed"),
        Err(m) => Reading::Unavailable(m),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::ScriptedCommandRunner;

    const F: &str = "/lib/modules/6.8.0/extra/nvidia.ko.xz";

    fn rpm_owner(r: &ScriptedCommandRunner) {
        r.ok(
            "rpm",
            &["-qf", "--queryformat", "%{NAME}\\t%{VERSION}-%{RELEASE}\\n", "--", F],
            "kmod-nvidia-6.8.0\t565.57.01-1.fc40\n",
        );
    }

    #[test]
    fn rpm_update_available() {
        let r = ScriptedCommandRunner::new();
        rpm_owner(&r);
        r.exit(
            "dnf",
            &["--quiet", "--cacheonly", "check-update"],
            100,
            "\nkmod-nvidia-6.8.0.x86_64   570.86.16-1.fc40   rpmfusion-nonfree-updates\n",
            "",
        );
        let i = check_package_update(&r, "nvidia", F);
        assert_eq!(i.manager, Some(PackageManager::Rpm));
        assert_eq!(i.package.value().map(String::as_str), Some("kmod-nvidia-6.8.0"));
        assert_eq!(i.installed.value().map(String::as_str), Some("565.57.01-1.fc40"));
        assert_eq!(i.update.value(), Some(&UpdateStatus::Available { version: "570.86.16-1.fc40".into() }));
        assert!(!i.is_kernel_package);
    }

    #[test]
    fn rpm_up_to_date_and_failures_are_distinct() {
        let r = ScriptedCommandRunner::new();
        rpm_owner(&r);
        r.exit("dnf", &["--quiet", "--cacheonly", "check-update"], 0, "", "");
        assert_eq!(check_package_update(&r, "nvidia", F).update.value(), Some(&UpdateStatus::UpToDate));

        let r = ScriptedCommandRunner::new();
        rpm_owner(&r);
        r.exit(
            "dnf",
            &["--quiet", "--cacheonly", "check-update"],
            1,
            "",
            "Cache-only enabled but no cache for 'updates'\n",
        );
        let i = check_package_update(&r, "nvidia", F);
        assert_eq!(i.update.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
        assert!(i.update.missing_reason().is_some_and(|m| m.detail.contains("cache")));

        let r = ScriptedCommandRunner::new();
        rpm_owner(&r);
        r.absent("dnf");
        assert_eq!(
            check_package_update(&r, "nvidia", F).update.missing_reason().map(|m| m.kind),
            Some(Unavailable::ServiceAbsent)
        );
    }

    #[test]
    fn a_package_missing_from_the_dnf_list_is_up_to_date_only_if_the_list_was_understood() {
        let listed = |text: &str, pkg: &str| dnf_listed(text, pkg);
        let newer = |v: &str| Some(UpdateStatus::Available { version: v.into() });
        // dnf 5: a heading, the rows, then what the updates would replace
        let five = "Upgrades\nbrowser.x86_64  1.101.68-1  browser-repo\nkmod-x.x86_64  3:2.0~rc1-1.fc44  updates\n\n\
                    Obsoleting packages\nkernel-headers.x86_64  7.3.8-201.fc44  mainline\n    old-headers.x86_64  7.3.8-1  mainline\n";
        assert_eq!(listed(five, "kmod-x").into_value(), newer("3:2.0~rc1-1.fc44"));
        assert_eq!(listed(five, "kernel-modules").into_value(), Some(UpdateStatus::UpToDate));
        assert_eq!(listed(five, "kmod").into_value(), Some(UpdateStatus::UpToDate), "a name is compared whole");
        for named_elsewhere in ["kernel-headers", "old-headers"] {
            assert!(listed(five, named_elsewhere).is_unavailable(), "{named_elsewhere} is replaced, not updated");
        }
        // dnf 4: a blank first line, a long name on its own line, a remark at the end
        let four = "\nxorg-x11-drv-nvidia-kmodsrc-long.x86_64\n                 3:580.1-1.fc40   nonfree\nb.noarch  1-1  updates\n\
                    Security: kernel-core-6.8.5-300.fc40.x86_64 is an installed security update\n";
        assert_eq!(listed(four, "xorg-x11-drv-nvidia-kmodsrc-long").into_value(), newer("3:580.1-1.fc40"));
        assert_eq!(listed(four, "b").into_value(), newer("1-1"));
        assert_eq!(listed(four, "kernel-core").into_value(), Some(UpdateStatus::UpToDate));
        // only replacements: understood, and nothing newer for the package asked about
        assert_eq!(listed("Obsoleting Packages\na.x86_64 1 r\n", "b").into_value(), Some(UpdateStatus::UpToDate));
        // exit 100 says there are updates: a list without a readable row says nothing about any package
        for junk in ["", "\n\n", "something went wrong\n", "Upgrades\n", "a.x86_64 $(id) repo\n", "a.x86_64\n"] {
            assert!(listed(junk, "a").is_unavailable() && listed(junk, "b").is_unavailable(), "{junk:?}");
        }
        assert!(listed("a.x86_64 1;2 repo\nb.x86_64 1 repo\n", "a").is_unavailable(), "an odd version is no answer");
    }

    #[test]
    fn an_update_list_that_was_cut_short_is_no_answer() {
        for (program, args, text) in [
            ("dnf", &["--quiet", "--cacheonly", "check-update"][..], "other.x86_64 1.0 repo\n"),
            ("pacman", &["-Qu"][..], "other 1 -> 2\n"),
        ] {
            for incomplete in [false, true] {
                let r = ScriptedCommandRunner::new();
                r.script(
                    program,
                    args,
                    hypsicare_core::ScriptedResponse::Output(CommandOutput {
                        exit: hypsicare_core::ExitInfo {
                            code: Some(if program == "dnf" { 100 } else { 0 }),
                            signal: None,
                        },
                        stdout: text.into(),
                        stderr: Vec::new(),
                        stdout_truncated: !incomplete,
                        stderr_truncated: false,
                        output_incomplete: incomplete,
                        timed_out: false,
                        cancelled: false,
                        duration: Duration::ZERO,
                    }),
                );
                let u = if program == "dnf" { dnf_update(&r, "kmod-x") } else { pacman_update(&r, "kmod-x") };
                assert!(u.is_unavailable(), "{program}, incomplete {incomplete}: {u:?}");
            }
        }
    }

    #[test]
    fn kernel_packages_are_flagged() {
        let r = ScriptedCommandRunner::new();
        r.ok(
            "rpm",
            &["-qf", "--queryformat", "%{NAME}\\t%{VERSION}-%{RELEASE}\\n", "--", F],
            "kernel-modules-core\t6.8.0-1.fc40\n",
        );
        r.exit("dnf", &["--quiet", "--cacheonly", "check-update"], 0, "", "");
        assert!(check_package_update(&r, "x", F).is_kernel_package);
    }

    #[test]
    fn dpkg_path_with_apt_policy() {
        let r = ScriptedCommandRunner::new();
        r.absent("rpm");
        r.ok("dpkg", &["-S", "--", F], "nvidia-dkms-550: /lib/modules/6.8.0/extra/nvidia.ko.xz\n");
        r.ok("dpkg-query", &["-W", "-f=${Version}\\n", "--", "nvidia-dkms-550"], "550.54.14-0ubuntu1\n");
        r.ok(
            "apt-cache",
            &["policy", "--", "nvidia-dkms-550"],
            "nvidia-dkms-550:\n  Installed: 550.54.14-0ubuntu1\n  Candidate: 550.90.07-0ubuntu1\n  Version table:\n",
        );
        r.ok("dpkg", &["--compare-versions", "550.90.07-0ubuntu1", "gt", "550.54.14-0ubuntu1"], "");
        let i = check_package_update(&r, "nvidia", F);
        assert_eq!(i.manager, Some(PackageManager::Dpkg));
        assert_eq!(i.update.value(), Some(&UpdateStatus::Available { version: "550.90.07-0ubuntu1".into() }));
        assert_eq!(i.installed.value().map(String::as_str), Some("550.54.14-0ubuntu1"));
    }

    #[test]
    fn apt_candidate_older_than_installed_is_not_an_update() {
        let mk = |cmp: Option<i32>| {
            let r = ScriptedCommandRunner::new();
            r.absent("rpm");
            r.ok("dpkg", &["-S", "--", F], "nvidia-dkms-560: /lib/modules/6.8.0/extra/nvidia.ko.xz\n");
            r.ok("dpkg-query", &["-W", "-f=${Version}\\n", "--", "nvidia-dkms-560"], "560.35.03-1\n");
            r.ok(
                "apt-cache",
                &["policy", "--", "nvidia-dkms-560"],
                "nvidia-dkms-560:\n  Installed: 560.35.03-1\n  Candidate: 560.28.03-0ubuntu1\n",
            );
            if let Some(code) = cmp {
                r.exit("dpkg", &["--compare-versions", "560.28.03-0ubuntu1", "gt", "560.35.03-1"], code, "", "");
            }
            check_package_update(&r, "nvidia", F)
        };
        // dpkg says the candidate is not greater: nothing to update (and no `apt-get install` proposal).
        assert_eq!(mk(Some(1)).update.value(), Some(&UpdateStatus::UpToDate));
        // dpkg failing or being unscripted leaves the order unknown: Unavailable, never a guess.
        assert!(mk(Some(2)).update.is_unavailable());
        assert!(mk(None).update.is_unavailable());
    }

    #[test]
    fn apt_versions_with_odd_characters_are_not_passed_to_dpkg() {
        let r = ScriptedCommandRunner::new();
        assert!(dpkg_is_newer(&r, "--help", "1.0").is_err());
        assert!(dpkg_is_newer(&r, "1.0", "1.0; rm -rf /").is_err());
        assert!(r.calls().is_empty());
    }

    #[test]
    fn pacman_path() {
        let mk = |qu: (i32, &str, &str)| {
            let r = ScriptedCommandRunner::new();
            r.absent("rpm");
            r.absent("dpkg");
            r.ok("pacman", &["-Qo", "-q", "--", F], "nvidia-dkms\n");
            r.ok("pacman", &["-Q", "--", "nvidia-dkms"], "nvidia-dkms 565.57.01-2\n");
            r.exit("pacman", &["-Qu"], qu.0, qu.1, qu.2);
            check_package_update(&r, "nvidia", F)
        };
        assert_eq!(
            mk((0, "nvidia-dkms 565.57.01-2 -> 570.86.16-1\n", "")).update.value(),
            Some(&UpdateStatus::Available { version: "570.86.16-1".into() })
        );
        assert_eq!(mk((1, "", "")).update.value(), Some(&UpdateStatus::UpToDate));
        assert_eq!(mk((0, "other 1-1 -> 2-1 [ignored]\n", "")).update.value(), Some(&UpdateStatus::UpToDate));
        assert!(mk((1, "", "warning: database file for 'core' does not exist\n")).update.is_unavailable());
        assert!(mk((0, "something else\n", "")).update.is_unavailable());
        assert_eq!(mk((1, "", "")).installed.value().map(String::as_str), Some("565.57.01-2"));
    }

    #[test]
    fn nothing_installed_and_hostile_inputs() {
        let r = ScriptedCommandRunner::new();
        for p in ["rpm", "dpkg", "pacman"] {
            r.absent(p);
        }
        let i = check_package_update(&r, "x", F);
        assert_eq!(i.package.missing_reason().map(|m| m.kind), Some(Unavailable::ServiceAbsent));
        assert!(i.manager.is_none());

        let r = ScriptedCommandRunner::new();
        for bad in ["--version", "/lib/x y.ko", "/lib/../x.ko", "relative.ko", "/lib/$(id).ko"] {
            assert!(check_package_update(&r, "x", bad).package.is_unavailable());
        }
        assert!(r.calls().is_empty());

        let r = ScriptedCommandRunner::new();
        r.ok("rpm", &["-qf", "--queryformat", "%{NAME}\\t%{VERSION}-%{RELEASE}\\n", "--", F], "--evil\t1\n");
        assert!(check_package_update(&r, "x", F).package.is_unavailable());
        assert_eq!(r.calls().len(), 1, "an invalid package name is never passed on");
    }

    #[test]
    fn unowned_file_is_not_present() {
        let r = ScriptedCommandRunner::new();
        r.exit(
            "rpm",
            &["-qf", "--queryformat", "%{NAME}\\t%{VERSION}-%{RELEASE}\\n", "--", F],
            1,
            "file /x is not owned by any package\n",
            "",
        );
        let i = check_package_update(&r, "x", F);
        assert_eq!(i.package.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        assert!(i.update.is_unavailable());
    }

    #[test]
    fn package_versions_for_the_three_families() {
        // Fedora: rpm + dnf --cacheonly
        let r = ScriptedCommandRunner::new();
        r.ok("rpm", &["-q", "--queryformat", "%{VERSION}-%{RELEASE}\\n", "--", "akmod-nvidia"], "580.76.05-1.fc44\n");
        r.exit(
            "dnf",
            &["--quiet", "--cacheonly", "check-update"],
            100,
            "akmod-nvidia.x86_64   3:580.82.09-1.fc44   rpmfusion-nonfree-updates\n",
            "",
        );
        let v = package_versions(&r, PackageManager::Rpm, "akmod-nvidia");
        assert_eq!(v.installed.value().map(String::as_str), Some("580.76.05-1.fc44"));
        assert_eq!(v.update.value(), Some(&UpdateStatus::Available { version: "3:580.82.09-1.fc44".into() }));
        assert!(!v.is_kernel_package);
        // Debian: dpkg-query + apt-cache policy (never apt update)
        let r = ScriptedCommandRunner::new();
        r.ok("dpkg-query", &["-W", "-f=${Version}\\n", "--", "nvidia-driver-570"], "570.86.15-0ubuntu1\n");
        r.ok(
            "apt-cache",
            &["policy", "--", "nvidia-driver-570"],
            "nvidia-driver-570:\n  Installed: 570.86.15-0ubuntu1\n  Candidate: 570.86.15-0ubuntu1\n",
        );
        let v = package_versions(&r, PackageManager::Dpkg, "nvidia-driver-570");
        assert_eq!(v.update.value(), Some(&UpdateStatus::UpToDate));
        assert!(r.calls().iter().all(|c| !format!("{c:?}").contains("update\"")), "{:?}", r.calls());
        // Arch: pacman -Q and -Qu against the local sync database
        let r = ScriptedCommandRunner::new();
        r.ok("pacman", &["-Q", "--", "nvidia-open"], "nvidia-open 575.57.08-4\n");
        r.exit("pacman", &["-Qu"], 0, "nvidia-open 575.57.08-4 -> 580.76.05-1\n", "");
        let v = package_versions(&r, PackageManager::Pacman, "nvidia-open");
        assert_eq!(v.installed.value().map(String::as_str), Some("575.57.08-4"));
        assert_eq!(v.update.value(), Some(&UpdateStatus::Available { version: "580.76.05-1".into() }));
    }

    #[test]
    fn package_versions_refuses_a_hostile_name_and_reports_a_missing_cache() {
        let r = ScriptedCommandRunner::new();
        let v = package_versions(&r, PackageManager::Rpm, "--evil");
        assert!(v.installed.is_unavailable() && v.update.is_unavailable());
        assert!(r.calls().is_empty());
        let r = ScriptedCommandRunner::new();
        r.ok("rpm", &["-q", "--queryformat", "%{VERSION}-%{RELEASE}\\n", "--", "kmod-x"], "1-1\n");
        r.exit("dnf", &["--quiet", "--cacheonly", "check-update"], 1, "", "Cache-only enabled but no cache\n");
        let v = package_versions(&r, PackageManager::Rpm, "kmod-x");
        assert!(v.update.missing_reason().is_some_and(|m| m.detail.contains("cache")), "{:?}", v.update);
    }
}
