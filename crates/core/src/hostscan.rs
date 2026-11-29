//! Host health: operating system, pending updates, and disks.
//!
//! The server runs [`HOST_SCAN_SCRIPT`] in a short-lived container that sees the
//! host's root filesystem read-only at `/host`, then parses the sections it
//! prints. Nothing on the host is changed. Package lists are read as they are;
//! the scan never refreshes them, so it costs a few seconds and no bandwidth.

use chrono::{NaiveDate, Utc};
use serde::{Deserialize, Serialize};

/// Small image used to run the probe: a POSIX shell, `df`, `du`, `chroot`.
pub const HOST_PROBE_IMAGE: &str =
    "alpine:3.22@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f";

/// Prints `@@section` markers followed by raw data. Errors go to /dev/null so
/// missing tools only leave a section empty.
pub const HOST_SCAN_SCRIPT: &str = r#"
H=/host
exec 2>/dev/null
echo @@os; cat $H/etc/os-release
echo @@kernel; cat $H/proc/sys/kernel/osrelease
echo @@uptime; cat $H/proc/uptime
echo @@mounts; cat $H/proc/1/mounts
echo @@df
awk '$3 ~ /^(ext2|ext3|ext4|xfs|btrfs|zfs|f2fs|vfat|exfat|jfs|reiserfs|ntfs|ntfs3)$/ {print $2}' $H/proc/1/mounts | sort -u | while read -r m; do
  m=$(printf '%b' "$m")
  printf '%s\t%s\t%s\n' "$m" "$(df -P -k "$H$m" | tail -n 1)" "$(df -P -i "$H$m" | tail -n 1)"
done
echo @@blocks
for d in $H/sys/block/*; do
  n=${d##*/}
  case "$n" in loop*|ram*|zram*|dm-*|sr*) continue ;; esac
  printf '%s %s %s %s\n' "$n" "$(cat $d/size)" "$(cat $d/queue/rotational)" "$(cat $d/device/model 2>/dev/null | tr ' ' '_')"
done
echo @@diskstats1; cat $H/proc/diskstats
sleep 1
echo @@diskstats2; cat $H/proc/diskstats
echo @@reboot; [ -e $H/var/run/reboot-required ] || [ -e $H/run/reboot-required ] && echo yes
if [ -x $H/usr/bin/apt ]; then
  echo @@manager; echo apt
  echo @@listsage; stat -c %Y $H/var/lib/apt/lists 2>/dev/null; stat -c %Y $H/var/lib/apt/periodic/update-success-stamp 2>/dev/null
  echo @@upgradable; chroot $H /usr/bin/apt list --upgradable 2>/dev/null | grep -v '^Listing'
elif [ -x $H/sbin/apk ]; then
  echo @@manager; echo apk
  echo @@listsage; stat -c %Y $H/var/cache/apk 2>/dev/null
  echo @@upgradable; chroot $H /sbin/apk version -l '<' 2>/dev/null | grep -v '^Installed'
elif [ -x $H/usr/bin/dnf ]; then
  echo @@manager; echo dnf
  echo @@upgradable; chroot $H /usr/bin/dnf -C -q check-update 2>/dev/null
  echo @@security; chroot $H /usr/bin/dnf -C -q updateinfo list --security 2>/dev/null
fi
echo @@end
"#;

/// Largest directories directly below one path, staying on its filesystem.
/// `$1` is the path inside the host; output is `kbytes<TAB>path`.
pub const DISK_USAGE_SCRIPT: &str = r#"
exec 2>/dev/null
timeout 120 du -x -k -d 1 "/host$1" | sort -rn | head -n 40
"#;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HostOs {
    pub id: String,
    pub name: String,
    pub version: String,
    pub pretty_name: String,
    pub kernel: String,
    pub uptime_secs: Option<u64>,
    /// End of security support, when known.
    pub support_ends: Option<NaiveDate>,
    /// `supported`, `ending_soon` (under 6 months), `end_of_life`, or `unknown`.
    pub support_status: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HostPackages {
    /// `apt`, `apk`, `dnf`, or empty when no supported package manager was found.
    pub manager: String,
    pub upgradable: usize,
    pub security: usize,
    /// First upgradable packages, security ones first.
    pub sample: Vec<String>,
    /// Days since the package lists were last refreshed, when known.
    pub lists_age_days: Option<u64>,
    pub reboot_required: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HostFilesystem {
    pub mount: String,
    pub source: String,
    pub fstype: String,
    pub read_only: bool,
    pub size_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub used_percent: f64,
    pub inodes_total: u64,
    pub inodes_used: u64,
    pub inodes_percent: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HostDisk {
    pub name: String,
    pub model: Option<String>,
    pub size_bytes: u64,
    pub rotational: bool,
    /// Share of the one-second sample the disk was busy, 0 to 100.
    pub busy_percent: f64,
    pub read_bytes_per_sec: f64,
    pub write_bytes_per_sec: f64,
    pub reads_total: u64,
    pub writes_total: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HostFinding {
    /// `critical`, `warning`, or `info`.
    pub severity: String,
    /// `os`, `updates`, `disk`, or `components`.
    pub category: String,
    pub check: String,
    pub title: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HostReport {
    pub os: HostOs,
    pub packages: HostPackages,
    pub filesystems: Vec<HostFilesystem>,
    pub disks: Vec<HostDisk>,
    pub findings: Vec<HostFinding>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DirUsage {
    pub path: String,
    pub size_bytes: u64,
}

/// End of standard security support per distribution release.
const SUPPORT: &[(&str, &str, &str)] = &[
    ("ubuntu", "16.04", "2021-04-30"),
    ("ubuntu", "18.04", "2023-05-31"),
    ("ubuntu", "20.04", "2025-05-31"),
    ("ubuntu", "22.04", "2027-06-01"),
    ("ubuntu", "23.10", "2024-07-11"),
    ("ubuntu", "24.04", "2029-05-31"),
    ("ubuntu", "24.10", "2025-07-10"),
    ("ubuntu", "25.04", "2026-01-15"),
    ("ubuntu", "25.10", "2026-07-09"),
    ("ubuntu", "26.04", "2031-05-31"),
    ("debian", "9", "2022-06-30"),
    ("debian", "10", "2024-06-30"),
    ("debian", "11", "2026-08-31"),
    ("debian", "12", "2028-06-30"),
    ("debian", "13", "2030-06-30"),
    ("centos", "7", "2024-06-30"),
    ("centos", "8", "2021-12-31"),
    ("rhel", "7", "2024-06-30"),
    ("rhel", "8", "2029-05-31"),
    ("rhel", "9", "2032-05-31"),
    ("rhel", "10", "2035-05-31"),
    ("rocky", "8", "2029-05-31"),
    ("rocky", "9", "2032-05-31"),
    ("rocky", "10", "2035-05-31"),
    ("almalinux", "8", "2029-03-01"),
    ("almalinux", "9", "2032-05-31"),
    ("almalinux", "10", "2035-05-31"),
    ("alpine", "3.18", "2025-05-09"),
    ("alpine", "3.19", "2025-11-01"),
    ("alpine", "3.20", "2026-04-01"),
    ("alpine", "3.21", "2026-11-01"),
    ("alpine", "3.22", "2027-05-01"),
    ("alpine", "3.23", "2027-11-01"),
    ("amzn", "2", "2026-06-30"),
    ("amzn", "2023", "2029-06-30"),
];

/// Support end date of `id`/`version` (`VERSION_ID`), when listed.
pub fn support_end(id: &str, version: &str) -> Option<NaiveDate> {
    let major = version.split('.').next().unwrap_or(version);
    let minor2: String = version.split('.').take(2).collect::<Vec<_>>().join(".");
    SUPPORT
        .iter()
        .find(|(os, release, _)| {
            *os == id
                && (*release == version
                    || *release == minor2
                    || (!release.contains('.') && *release == major))
        })
        .and_then(|(_, _, date)| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
}

fn sections(output: &str) -> std::collections::HashMap<&str, Vec<&str>> {
    let mut map = std::collections::HashMap::new();
    let mut current: Option<&str> = None;
    for line in output.lines() {
        if let Some(name) = line.strip_prefix("@@") {
            current = Some(name.trim());
            map.entry(name.trim()).or_insert_with(Vec::new);
        } else if let Some(name) = current {
            map.entry(name).or_insert_with(Vec::new).push(line);
        }
    }
    map
}

fn os_value(lines: &[&str], key: &str) -> String {
    lines
        .iter()
        .find_map(|line| line.strip_prefix(&format!("{key}=")))
        .map(|value| value.trim().trim_matches('"').to_owned())
        .unwrap_or_default()
}

fn parse_df(line: &str) -> Option<(u64, u64, u64)> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 4 {
        return None;
    }
    let total = fields[1].parse().ok()?;
    let used = fields[2].parse().ok()?;
    let available = fields[3].parse().ok()?;
    Some((total, used, available))
}

fn percent(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (part as f64 / total as f64 * 1000.0).round() / 10.0
    }
}

/// `(reads, sectors_read, writes, sectors_written, io_ms)` per device.
fn diskstats(lines: &[&str]) -> std::collections::HashMap<String, (u64, u64, u64, u64, u64)> {
    lines
        .iter()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 13 {
                return None;
            }
            let n = |i: usize| f[i].parse::<u64>().unwrap_or(0);
            Some((f[2].to_owned(), (n(3), n(5), n(7), n(9), n(12))))
        })
        .collect()
}

/// Parse the output of [`HOST_SCAN_SCRIPT`]. `today` decides support status.
pub fn parse_host_scan(output: &str, today: NaiveDate) -> HostReport {
    let map = sections(output);
    let get = |name: &str| map.get(name).cloned().unwrap_or_default();
    let os_lines = get("os");
    let id = os_value(&os_lines, "ID");
    let version = os_value(&os_lines, "VERSION_ID");
    let support_ends = support_end(&id, &version);
    let support_status = match support_ends {
        None => "unknown",
        Some(end) if end < today => "end_of_life",
        Some(end) if (end - today).num_days() < 183 => "ending_soon",
        Some(_) => "supported",
    };
    let os = HostOs {
        name: os_value(&os_lines, "NAME"),
        pretty_name: os_value(&os_lines, "PRETTY_NAME"),
        id,
        version,
        kernel: get("kernel")
            .first()
            .map(|k| k.trim().to_owned())
            .unwrap_or_default(),
        uptime_secs: get("uptime")
            .first()
            .and_then(|line| line.split_whitespace().next())
            .and_then(|value| value.parse::<f64>().ok())
            .map(|secs| secs as u64),
        support_ends,
        support_status: support_status.into(),
    };

    let mounts = get("mounts");
    let mount_info = |target: &str| {
        mounts.iter().find_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            (f.len() >= 4 && f[1].replace("\\040", " ") == target).then(|| {
                (
                    f[0].to_owned(),
                    f[2].to_owned(),
                    f[3].split(',').any(|o| o == "ro"),
                )
            })
        })
    };
    let mut filesystems: Vec<HostFilesystem> = get("df")
        .iter()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 3 {
                return None;
            }
            let (size, used, available) = parse_df(parts[1])?;
            let (inodes_total, inodes_used, _) = parse_df(parts[2]).unwrap_or((0, 0, 0));
            let (source, fstype, read_only) = mount_info(parts[0]).unwrap_or_default();
            Some(HostFilesystem {
                mount: parts[0].to_owned(),
                source,
                fstype,
                read_only,
                size_bytes: size * 1024,
                used_bytes: used * 1024,
                available_bytes: available * 1024,
                used_percent: percent(used, used + available),
                inodes_total,
                inodes_used,
                inodes_percent: percent(inodes_used, inodes_total),
            })
        })
        .collect();
    // Bind mounts and btrfs subvolumes show the same filesystem twice; keep the first.
    let mut seen = std::collections::HashSet::new();
    filesystems
        .retain(|fs| fs.source.is_empty() || seen.insert((fs.source.clone(), fs.size_bytes)));

    let before = diskstats(&get("diskstats1"));
    let after = diskstats(&get("diskstats2"));
    let disks = get("blocks")
        .iter()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 3 {
                return None;
            }
            let name = f[0].to_owned();
            let (r1, rs1, w1, ws1, io1) = before.get(&name).copied().unwrap_or_default();
            let (r2, rs2, w2, ws2, io2) =
                after.get(&name).copied().unwrap_or((r1, rs1, w1, ws1, io1));
            Some(HostDisk {
                model: f
                    .get(3)
                    .map(|m| m.replace('_', " ").trim().to_owned())
                    .filter(|m| !m.is_empty()),
                size_bytes: f[1].parse::<u64>().unwrap_or(0) * 512,
                rotational: f[2] == "1",
                busy_percent: (io2.saturating_sub(io1) as f64 / 10.0).min(100.0),
                read_bytes_per_sec: rs2.saturating_sub(rs1) as f64 * 512.0,
                write_bytes_per_sec: ws2.saturating_sub(ws1) as f64 * 512.0,
                reads_total: r2,
                writes_total: w2,
                name,
            })
        })
        .collect();

    let manager = get("manager")
        .first()
        .map(|m| m.trim().to_owned())
        .unwrap_or_default();
    let upgradable: Vec<String> = get("upgradable")
        .iter()
        .map(|line| line.trim())
        .filter(|line| {
            !line.is_empty() && !line.starts_with("WARNING") && !line.starts_with("Last metadata")
        })
        .map(str::to_owned)
        .collect();
    let security_lines: Vec<String> = if manager == "dnf" {
        get("security")
            .iter()
            .filter(|line| line.split_whitespace().nth(1) == Some("security"))
            .map(|line| line.trim().to_owned())
            .collect()
    } else {
        upgradable
            .iter()
            .filter(|line| line.contains("-security"))
            .cloned()
            .collect()
    };
    let mut sample: Vec<String> = security_lines.iter().take(25).cloned().collect();
    for line in &upgradable {
        if sample.len() >= 25 {
            break;
        }
        if !sample.contains(line) {
            sample.push(line.clone());
        }
    }
    let now = Utc::now().timestamp();
    let lists_age_days = get("listsage")
        .iter()
        .filter_map(|line| line.trim().parse::<i64>().ok())
        .max()
        .map(|stamp| ((now - stamp).max(0) / 86_400) as u64);
    let packages = HostPackages {
        manager,
        upgradable: upgradable.len().max(security_lines.len()),
        security: security_lines.len(),
        sample: sample
            .into_iter()
            .map(|line| line.chars().take(200).collect())
            .collect(),
        lists_age_days,
        reboot_required: get("reboot").iter().any(|line| line.trim() == "yes"),
    };
    let mut report = HostReport {
        os,
        packages,
        filesystems,
        disks,
        findings: Vec::new(),
    };
    report.findings = host_findings(&report);
    report
}

fn finding(
    severity: &str,
    category: &str,
    check: &str,
    title: String,
    detail: String,
) -> HostFinding {
    HostFinding {
        severity: severity.into(),
        category: category.into(),
        check: check.into(),
        title,
        detail,
    }
}

/// Problems worth acting on, critical first.
pub fn host_findings(report: &HostReport) -> Vec<HostFinding> {
    let mut out = Vec::new();
    let os = &report.os;
    let name = if os.pretty_name.is_empty() {
        &os.name
    } else {
        &os.pretty_name
    };
    match os.support_status.as_str() {
        "end_of_life" => out.push(finding(
            "critical",
            "os",
            "os_end_of_life",
            format!("{name} no longer gets security updates"),
            format!(
                "Support ended on {}. Upgrade to a supported release.",
                os.support_ends.map(|d| d.to_string()).unwrap_or_default()
            ),
        )),
        "ending_soon" => out.push(finding(
            "warning",
            "os",
            "os_support_ending",
            format!("{name} support ends soon"),
            format!(
                "Security updates stop on {}. Plan the upgrade to the next release.",
                os.support_ends.map(|d| d.to_string()).unwrap_or_default()
            ),
        )),
        _ => {}
    }
    let packages = &report.packages;
    if packages.security > 0 {
        out.push(finding(
            if packages.security >= 10 {
                "critical"
            } else {
                "warning"
            },
            "updates",
            "security_updates",
            format!("{} security update(s) waiting", packages.security),
            match packages.manager.as_str() {
                "apt" => "Install them with: sudo apt update && sudo apt upgrade".into(),
                "dnf" => "Install them with: sudo dnf upgrade --security".into(),
                "apk" => "Install them with: apk upgrade".into(),
                _ => "Install the pending security updates.".into(),
            },
        ));
    }
    if packages.upgradable > packages.security {
        out.push(finding(
            "info",
            "updates",
            "updates",
            format!(
                "{} package update(s) available",
                packages.upgradable - packages.security
            ),
            "Regular updates; install them during a quiet period.".into(),
        ));
    }
    if packages.reboot_required {
        out.push(finding(
            "warning",
            "updates",
            "reboot_required",
            "A reboot is needed to finish updates".into(),
            "Updated kernel or libraries are installed but not running yet.".into(),
        ));
    }
    if packages.lists_age_days.is_some_and(|days| days > 7) {
        out.push(finding(
            "info",
            "updates",
            "package_lists_stale",
            format!("Package lists are {} days old", packages.lists_age_days.unwrap_or(0)),
            "Pending updates may be missing from this report. Enable unattended upgrades or run the package manager's update.".into(),
        ));
    }
    if packages.manager.is_empty() {
        out.push(finding(
            "info",
            "updates",
            "package_manager_unknown",
            "Updates could not be checked".into(),
            "No apt, apk or dnf was found on the host.".into(),
        ));
    }
    for fs in &report.filesystems {
        if fs.used_percent >= 90.0 {
            out.push(finding(
                if fs.used_percent >= 95.0 { "critical" } else { "warning" },
                "disk",
                "disk_full",
                format!("{} is {:.0}% full", fs.mount, fs.used_percent),
                "Free space: prune Docker images (System → Load → Prune), lower log and backup retention, or grow the disk.".into(),
            ));
        } else if fs.used_percent >= 80.0 {
            out.push(finding(
                "info",
                "disk",
                "disk_filling",
                format!("{} is {:.0}% full", fs.mount, fs.used_percent),
                "Keep an eye on growth; use the disk analysis to find large folders.".into(),
            ));
        }
        if fs.inodes_percent >= 90.0 {
            out.push(finding(
                "warning",
                "disk",
                "inodes_full",
                format!("{} has used {:.0}% of its inodes", fs.mount, fs.inodes_percent),
                "Many small files (caches, sessions, mail queues) can exhaust inodes even with free space.".into(),
            ));
        }
        if fs.read_only && (fs.mount == "/" || fs.mount.starts_with("/var")) {
            out.push(finding(
                "critical",
                "disk",
                "filesystem_read_only",
                format!("{} is mounted read-only", fs.mount),
                "The kernel usually remounts a filesystem read-only after disk errors. Check the disk and the system log.".into(),
            ));
        }
    }
    for disk in &report.disks {
        if disk.busy_percent >= 90.0 {
            out.push(finding(
                "warning",
                "disk",
                "disk_busy",
                format!(
                    "Disk {} was {:.0}% busy during the scan",
                    disk.name, disk.busy_percent
                ),
                "Sustained I/O slows databases and builds; check which services write the most."
                    .into(),
            ));
        }
    }
    sort_host_findings(&mut out);
    out
}

pub fn sort_host_findings(findings: &mut [HostFinding]) {
    let rank = |s: &str| match s {
        "critical" => 0,
        "warning" => 1,
        _ => 2,
    };
    findings.sort_by_key(|f| rank(&f.severity));
}

/// Parse `kbytes<TAB>path` lines of [`DISK_USAGE_SCRIPT`], dropping the `/host` prefix.
pub fn parse_disk_usage(output: &str) -> Vec<DirUsage> {
    output
        .lines()
        .filter_map(|line| {
            let (size, path) = line.split_once('\t')?;
            let path = path.strip_prefix("/host").unwrap_or(path);
            Some(DirUsage {
                path: if path.is_empty() {
                    "/".into()
                } else {
                    path.to_owned()
                },
                size_bytes: size.trim().parse::<u64>().ok()? * 1024,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "@@os\nPRETTY_NAME=\"Ubuntu 20.04.6 LTS\"\nNAME=\"Ubuntu\"\nVERSION_ID=\"20.04\"\nID=ubuntu\n@@kernel\n5.4.0-200-generic\n@@uptime\n86400.5 100.0\n@@mounts\n/dev/sda1 / ext4 rw,relatime 0 0\n/dev/sdb1 /data xfs ro,relatime 0 0\n@@df\n/\t/dev/sda1 100000 95000 5000 95% /host\t/dev/sda1 6000 600 5400 10% /host\n/data\t/dev/sdb1 200000 10 199990 1% /host/data\t/dev/sdb1 100 95 5 95% /host/data\n@@blocks\nsda 41943040 0 QEMU_HARDDISK\n@@diskstats1\n   8       0 sda 100 0 2000 0 50 0 4000 0 0 100 0\n@@diskstats2\n   8       0 sda 110 0 2200 0 60 0 4400 0 0 1050 0\n@@reboot\nyes\n@@manager\napt\n@@upgradable\nopenssl/focal-security 1.1.1f-1ubuntu2.24 amd64 [upgradable from: 1.1.1f-1ubuntu2.23]\ncurl/focal-updates 7.68.0-1ubuntu2.25 amd64 [upgradable from: 7.68.0-1ubuntu2.24]\n@@end\n";

    #[test]
    fn parses_a_scan() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 29).unwrap();
        let report = parse_host_scan(SAMPLE, today);
        assert_eq!(report.os.id, "ubuntu");
        assert_eq!(report.os.support_status, "end_of_life");
        assert_eq!(report.os.uptime_secs, Some(86400));
        assert_eq!(report.packages.upgradable, 2);
        assert_eq!(report.packages.security, 1);
        assert!(report.packages.sample[0].starts_with("openssl"));
        assert!(report.packages.reboot_required);
        assert_eq!(report.filesystems.len(), 2);
        assert_eq!(report.filesystems[0].used_percent, 95.0);
        assert!(report.filesystems[1].read_only);
        assert_eq!(report.filesystems[1].inodes_percent, 95.0);
        let disk = &report.disks[0];
        assert_eq!(disk.size_bytes, 41943040 * 512);
        assert_eq!(disk.busy_percent, 95.0);
        assert_eq!(disk.write_bytes_per_sec, 400.0 * 512.0);
        let checks: Vec<&str> = report.findings.iter().map(|f| f.check.as_str()).collect();
        assert_eq!(checks[0], "os_end_of_life");
        for check in [
            "security_updates",
            "reboot_required",
            "disk_full",
            "inodes_full",
            "disk_busy",
            "updates",
        ] {
            assert!(checks.contains(&check), "{check} in {checks:?}");
        }
        assert!(
            !checks.contains(&"filesystem_read_only"),
            "/data read-only is not flagged"
        );
    }

    #[test]
    fn support_table() {
        assert_eq!(
            support_end("ubuntu", "22.04"),
            NaiveDate::from_ymd_opt(2027, 6, 1)
        );
        assert_eq!(
            support_end("debian", "12"),
            NaiveDate::from_ymd_opt(2028, 6, 30)
        );
        assert_eq!(
            support_end("rocky", "9.4"),
            NaiveDate::from_ymd_opt(2032, 5, 31)
        );
        assert_eq!(
            support_end("alpine", "3.21.2"),
            NaiveDate::from_ymd_opt(2026, 11, 1)
        );
        assert_eq!(support_end("plan9", "4"), None);
        let soon = parse_host_scan(
            "@@os\nID=debian\nVERSION_ID=\"11\"\n",
            NaiveDate::from_ymd_opt(2026, 5, 1).unwrap(),
        );
        assert_eq!(soon.os.support_status, "ending_soon");
    }

    #[test]
    fn disk_usage_lines() {
        let rows = parse_disk_usage("2048\t/host/var\n1024\t/host/var/lib\n10\t/host\n");
        assert_eq!(rows[0].path, "/var");
        assert_eq!(rows[0].size_bytes, 2048 * 1024);
        assert_eq!(rows[2].path, "/");
    }
}
