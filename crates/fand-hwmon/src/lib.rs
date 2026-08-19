//! Read-only discovery of what a machine's hwmon tree actually contains, so
//! a config can be written for hardware nobody has seen.
//!
//! Deliberately separate from the daemon's `HwmonDevice`, which exists to
//! *control* fans: nothing here writes, and nothing here needs root. Every
//! entry point takes the sysfs root as a parameter so the whole crate is
//! testable against a fake directory tree.
//!
//! `fand-core` would be the obvious home, but it is I/O-free on purpose;
//! this crate is the shared one instead — `fand --check`, `fanctl detect`
//! and the GUI all read the machine through it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

pub mod skeleton;

pub use skeleton::{skeleton, Skeleton};

/// Where hwmon lives on a running Linux system.
pub const HWMON_ROOT: &str = "/sys/class/hwmon";

/// One hwmon device: a sensor chip, a GPU, an NVMe drive, anything that
/// registered itself. Only chips with both a pwm and a live fan can be a
/// fand *channel* host; the rest are potential temperature sources.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Chip {
    /// Contents of the chip's `name` file — what config refers to it by.
    pub name: String,
    pub dir: PathBuf,
    pub fans: Vec<Fan>,
    /// Indices of the `pwmN` control files present. Not contiguous in
    /// practice: an NCT6799 exposes pwm1-5 and pwm7.
    pub pwms: Vec<u32>,
    pub temps: Vec<Temp>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Fan {
    pub index: u32,
    /// None when the tachometer file could not be read at all.
    pub rpm: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Temp {
    pub index: u32,
    /// The chip's own `tempN_label`, when it publishes one ("CPUTIN",
    /// "Tctl").
    pub label: Option<String>,
    pub celsius: Option<f64>,
}

impl Chip {
    /// The sysfs input filename a config would name for this temperature.
    pub fn temp_input(temp: &Temp) -> String {
        format!("temp{}_input", temp.index)
    }

    /// Headers reporting rotation under whatever is currently driving them.
    /// A 0-RPM header is either empty or stopped; either way fand refuses to
    /// control it, so it must not appear in a generated config.
    pub fn live_fans(&self) -> impl Iterator<Item = &Fan> {
        self.fans.iter().filter(|f| f.rpm.is_some_and(|r| r > 0))
    }

    /// Channels this chip could actually drive: a live tach *and* a matching
    /// pwm file, since fand needs the tach to prove the header is real.
    pub fn controllable(&self) -> Vec<u32> {
        self.live_fans()
            .map(|f| f.index)
            .filter(|i| self.pwms.contains(i))
            .collect()
    }
}

/// Names shared by more than one chip. Config resolves a device by name, so
/// a duplicate is ambiguous — the daemon takes whichever the kernel happens
/// to enumerate first, and that order is not stable across boots.
pub fn ambiguous_names(chips: &[Chip]) -> Vec<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for chip in chips {
        *counts.entry(chip.name.as_str()).or_default() += 1;
    }
    counts
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(name, _)| name.to_string())
        .collect()
}

/// Every hwmon device under `root`, sorted by name then directory.
///
/// Only the directory walk can fail. An individual attribute that will not
/// read (permissions, a sensor returning EIO) becomes `None` rather than
/// killing the scan — a half-readable chip is still worth reporting.
pub fn scan(root: &Path) -> Result<Vec<Chip>> {
    let entries = fs::read_dir(root).with_context(|| format!("reading {}", root.display()))?;
    let mut chips = Vec::new();
    for entry in entries {
        let dir = entry?.path();
        let Ok(name) = fs::read_to_string(dir.join("name")) else {
            continue;
        };
        chips.push(read_chip(name.trim().to_string(), dir)?);
    }
    // read_dir order is arbitrary; without this the output would reshuffle
    // between runs on the same machine.
    chips.sort_by(|a, b| (&a.name, &a.dir).cmp(&(&b.name, &b.dir)));
    Ok(chips)
}

fn read_chip(name: String, dir: PathBuf) -> Result<Chip> {
    let mut fans = Vec::new();
    let mut pwms = Vec::new();
    let mut temp_indices = Vec::new();

    let entries = fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?;
    for entry in entries {
        let Some(fname) = entry?.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if let Some(i) = index_of(&fname, "fan", Some("_input")) {
            fans.push(Fan {
                index: i,
                rpm: read_number(&dir, &fname).and_then(|v| u32::try_from(v).ok()),
            });
        } else if let Some(i) = index_of(&fname, "pwm", None) {
            pwms.push(i);
        } else if let Some(i) = index_of(&fname, "temp", Some("_input")) {
            temp_indices.push(i);
        }
    }

    let mut temps: Vec<Temp> = temp_indices
        .into_iter()
        .map(|index| Temp {
            index,
            label: fs::read_to_string(dir.join(format!("temp{index}_label")))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            celsius: read_number(&dir, &format!("temp{index}_input")).map(|v| v as f64 / 1000.0),
        })
        .collect();

    fans.sort_by_key(|f| f.index);
    pwms.sort_unstable();
    temps.sort_by_key(|t| t.index);
    Ok(Chip {
        name,
        dir,
        fans,
        pwms,
        temps,
    })
}

/// `fan3_input` → 3 for ("fan", Some("_input")); `pwm3` → 3 for
/// ("pwm", None). The suffix must be exact, so `pwm3_enable` is not a pwm
/// control file and `fan3_target` is not a tachometer.
fn index_of(fname: &str, prefix: &str, suffix: Option<&str>) -> Option<u32> {
    let rest = fname.strip_prefix(prefix)?;
    let digits = match suffix {
        Some(s) => rest.strip_suffix(s)?,
        None => rest,
    };
    digits.parse().ok()
}

fn read_number(dir: &Path, fname: &str) -> Option<i64> {
    fs::read_to_string(dir.join(fname))
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An NCT6799-shaped chip (two live headers, three empty, a pwm with no
    /// tach) plus a temperature-only chip and a duplicate name.
    fn fake_root() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();

        let nct = root.path().join("hwmon4");
        fs::create_dir(&nct).unwrap();
        fs::write(nct.join("name"), "nct6799\n").unwrap();
        for (i, rpm) in [(1, 636), (2, 775), (3, 0), (4, 0), (5, 0)] {
            fs::write(nct.join(format!("fan{i}_input")), format!("{rpm}\n")).unwrap();
            fs::write(nct.join(format!("pwm{i}")), "120\n").unwrap();
            fs::write(nct.join(format!("pwm{i}_enable")), "5\n").unwrap();
        }
        fs::write(nct.join("pwm7"), "80\n").unwrap();
        fs::write(nct.join("fan7_target"), "0\n").unwrap();
        fs::write(nct.join("temp1_input"), "41000\n").unwrap();
        fs::write(nct.join("temp1_label"), "SYSTIN\n").unwrap();

        let k10 = root.path().join("hwmon5");
        fs::create_dir(&k10).unwrap();
        fs::write(k10.join("name"), "k10temp\n").unwrap();
        fs::write(k10.join("temp1_input"), "43700\n").unwrap();
        fs::write(k10.join("temp1_label"), "Tctl\n").unwrap();

        for i in [0, 1] {
            let nvme = root.path().join(format!("hwmon{i}"));
            fs::create_dir(&nvme).unwrap();
            fs::write(nvme.join("name"), "nvme\n").unwrap();
            fs::write(nvme.join("temp1_input"), "38000\n").unwrap();
        }
        root
    }

    fn scanned() -> Vec<Chip> {
        scan(fake_root().path()).unwrap()
    }

    fn chip(chips: &[Chip], name: &str) -> Chip {
        chips.iter().find(|c| c.name == name).unwrap().clone()
    }

    #[test]
    fn finds_every_chip_sorted_by_name() {
        let chips = scanned();
        let names: Vec<&str> = chips.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["k10temp", "nct6799", "nvme", "nvme"]);
    }

    #[test]
    fn a_directory_without_a_name_file_is_not_a_chip() {
        let root = fake_root();
        fs::create_dir(root.path().join("hwmon9")).unwrap();
        assert_eq!(scan(root.path()).unwrap().len(), 4);
    }

    #[test]
    fn collects_fans_pwms_and_temps() {
        let nct = chip(&scanned(), "nct6799");
        assert_eq!(
            nct.fans.iter().map(|f| f.index).collect::<Vec<_>>(),
            [1, 2, 3, 4, 5]
        );
        assert_eq!(nct.fans[0].rpm, Some(636));
        // pwm7 has no tach, and pwmN_enable is not a control file.
        assert_eq!(nct.pwms, [1, 2, 3, 4, 5, 7]);
        assert_eq!(nct.temps.len(), 1);
        assert_eq!(nct.temps[0].label.as_deref(), Some("SYSTIN"));
    }

    #[test]
    fn fan_target_is_not_a_tachometer() {
        assert!(!chip(&scanned(), "nct6799")
            .fans
            .iter()
            .any(|f| f.index == 7));
    }

    #[test]
    fn controllable_needs_a_live_tach_and_a_pwm() {
        // fan1/fan2 spin and have pwms; fan3-5 read 0; pwm7 has no tach.
        assert_eq!(chip(&scanned(), "nct6799").controllable(), [1, 2]);
        assert!(chip(&scanned(), "k10temp").controllable().is_empty());
    }

    #[test]
    fn temps_carry_labels_and_values() {
        let k10 = chip(&scanned(), "k10temp");
        assert_eq!(k10.temps[0].celsius, Some(43.7));
        assert_eq!(Chip::temp_input(&k10.temps[0]), "temp1_input");
    }

    #[test]
    fn unreadable_attribute_is_none_not_an_error() {
        let root = fake_root();
        fs::write(root.path().join("hwmon5/temp1_input"), "not a number\n").unwrap();
        let k10 = chip(&scan(root.path()).unwrap(), "k10temp");
        assert_eq!(k10.temps[0].celsius, None);
        assert_eq!(
            k10.temps[0].label.as_deref(),
            Some("Tctl"),
            "rest still read"
        );
    }

    #[test]
    fn duplicate_names_are_reported() {
        assert_eq!(ambiguous_names(&scanned()), ["nvme"]);
    }

    #[test]
    fn missing_root_is_an_error() {
        assert!(scan(Path::new("/definitely/not/here")).is_err());
    }
}
