use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use log::{debug, error, warn};

const POWER_SUPPLY_DIR: &str = "/sys/class/power_supply";

/// Topology and slow metadata (design capacity, cycle count, charge limit) do
/// not change at watt-poll speed. Re-checking them every few seconds still
/// detects hotplugged batteries and threshold edits promptly while keeping the
/// 4 Hz active loop to live readings only.
const METADATA_REFRESH: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default)]
pub struct BatteryInfo {
    pub name: String,
    /// Magnitude in watts. `None` means the driver exposed no usable rate,
    /// which is different from a real zero-watt reading.
    pub energy_rate: Option<f64>,
    pub percentage: Option<f64>,
    pub status: String,
    pub energy: Option<f64>,
    pub energy_full: Option<f64>,
    /// Optional: not every driver exposes energy_full_design.
    pub energy_full_design: Option<f64>,
    pub(crate) charge_health: Option<f64>,
    /// Optional: kernel reports cycles as an integer, absent on many devices.
    pub cycle_count: Option<u64>,
    /// Optional: degrees C, the kernel reports tenths of a degree.
    pub temperature: Option<f64>,
    /// Optional: kernel charge-control end threshold, as a percentage.
    pub charge_limit: Option<f64>,
}

impl BatteryInfo {
    /// Capacity-based health for this specific battery. Kept per-device so a
    /// multi-battery machine never attributes one battery's ratio to another.
    pub fn health_percentage(&self) -> Option<f64> {
        if let (Some(design), Some(full)) = (
            self.energy_full_design.filter(|design| *design > 0.0),
            self.energy_full.filter(|full| *full > 0.0),
        ) {
            return Some(full / design * 100.0);
        }
        self.charge_health
    }

    /// True when at least one live value could be read. A directory that
    /// vanished after discovery otherwise turns into an all-`None` ghost entry.
    fn has_usable_reading(&self) -> bool {
        self.percentage.is_some()
            || self.energy_rate.is_some()
            || self.energy.is_some()
            || !self.status.is_empty()
    }
}

#[derive(Debug, Clone, Default)]
pub struct BatteryData {
    pub energy_rate: Option<f64>,
    pub percentage: Option<f64>,
    pub status: String,
    pub energy: Option<f64>,
    pub energy_full: Option<f64>,
    pub energy_full_design: Option<f64>,
    pub cycle_count: Option<u64>,
    pub temperature: Option<f64>,
    pub charge_limit: Option<f64>,
    pub batteries: Vec<BatteryInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollError {
    /// No system or fallback battery exists under power_supply.
    Absent,
    /// A battery path exists but its readings could not be used.
    Unreadable,
}

impl std::fmt::Display for PollError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent => f.write_str("no battery detected"),
            Self::Unreadable => f.write_str("battery data unreadable"),
        }
    }
}

/// Static values cached between metadata refreshes. Live values (percentage,
/// power, energy, status, temperature) are still read on every poll.
#[derive(Debug, Clone, Default)]
struct StaticMeta {
    energy_full_design: Option<f64>,
    charge_full_design: Option<f64>,
    cycle_count: Option<u64>,
    charge_limit: Option<f64>,
}

#[derive(Debug, Default)]
struct SupplyCache {
    dir: Option<PathBuf>,
    paths_checked: Option<Instant>,
    paths: Vec<PathBuf>,
    meta: HashMap<PathBuf, StaticMeta>,
}

impl SupplyCache {
    fn sample(&mut self, dir: &Path, now: Instant) -> Result<BatteryData, PollError> {
        let topology_stale = self.dir.as_deref() != Some(dir)
            || self
                .paths_checked
                .is_none_or(|checked| now.duration_since(checked) >= METADATA_REFRESH);
        if topology_stale {
            self.paths = collect_batteries(dir)?;
            self.dir = Some(dir.to_path_buf());
            self.paths_checked = Some(now);
            // Static attributes are read once per topology refresh, so a
            // battery replaced under the same name also gets fresh metadata.
            self.meta = self
                .paths
                .iter()
                .map(|path| (path.clone(), read_static_meta(path)))
                .collect();
        }

        let result = poll_paths(&self.paths, |path| {
            self.meta
                .get(path)
                .ok_or_else(|| "missing static battery metadata".to_string())
                .and_then(|meta| read_battery_info_with(path, Some(meta)))
        });
        if result.is_err() {
            // Do not keep reusing an empty topology after a read failure;
            // rediscover supplies on the next attempt.
            self.paths_checked = None;
        }
        result
    }
}

static SUPPLY_CACHE: LazyLock<Mutex<SupplyCache>> =
    LazyLock::new(|| Mutex::new(SupplyCache::default()));

fn read_static_meta(path: &Path) -> StaticMeta {
    StaticMeta {
        energy_full_design: read_energy_wh(path, "energy_full_design").ok(),
        charge_full_design: read_f64(path, "charge_full_design").ok(),
        cycle_count: read_trimmed(path, "cycle_count")
            .ok()
            .and_then(|value| value.parse().ok()),
        charge_limit: read_trimmed(path, "charge_control_end_threshold")
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|limit| *limit > 0.0 && *limit <= 100.0),
    }
}

#[cfg(test)]
fn read_battery_info(path: &Path) -> Result<BatteryInfo, String> {
    let meta = read_static_meta(path);
    read_battery_info_with(path, Some(&meta))
}

fn read_battery_info_with(
    path: &Path,
    meta: Option<&StaticMeta>,
) -> Result<BatteryInfo, String> {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let status = read_trimmed(path, "status").unwrap_or_default();
    let energy_now = read_energy_wh(path, "energy_now").ok();
    let energy_full = read_energy_wh(path, "energy_full").ok();
    let charge_now = read_trimmed(path, "charge_now")
        .ok()
        .and_then(|value| value.parse::<f64>().ok());
    let charge_full = read_trimmed(path, "charge_full")
        .ok()
        .and_then(|value| value.parse::<f64>().ok());
    let voltage = read_f64(path, "voltage_now").ok();

    // Charge-only drivers can still yield a percentage without voltage,
    // energy readings, or a capacity attribute.
    let percentage = read_f64(path, "capacity")
        .ok()
        .or_else(|| {
            let (now, full) = energy_now.zip(energy_full)?;
            (full > 0.0).then_some(now / full * 100.0)
        })
        .or_else(|| {
            let (now, full) = charge_now.zip(charge_full)?;
            (full > 0.0).then_some(now / full * 100.0)
        })
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 100.0));

    let energy = energy_now.or_else(|| {
        let (now, voltage) = charge_now.zip(voltage)?;
        Some(now * voltage / 1_000_000_000_000.0)
    });
    let energy_full = energy_full.or_else(|| {
        let (full, voltage) = charge_full.zip(voltage)?;
        Some(full * voltage / 1_000_000_000_000.0)
    });
    let (status, energy_rate) = match read_power_watts(path).ok() {
        Some(rate) => {
            let (status, rate) = normalize_power(status, rate);
            (status, Some(rate))
        }
        None => (status, None),
    };

    // Optional attributes. Never `?` these: a driver missing one of them must
    // still report its battery, just without the values that depend on it.
    let fresh_meta;
    let meta = match meta {
        Some(meta) => meta,
        None => {
            fresh_meta = read_static_meta(path);
            &fresh_meta
        }
    };
    let energy_full_design = meta.energy_full_design;
    let charge_health = if energy_full_design.is_some_and(|design| design > 0.0)
        && energy_full.is_some_and(|full| full > 0.0)
    {
        None
    } else {
        charge_full
            .zip(meta.charge_full_design)
            .filter(|(full, design)| *full > 0.0 && *design > 0.0)
            .map(|(full, design)| full / design * 100.0)
    };
    let temperature = read_f64(path, "temp").ok().map(|t| t / 10.0);

    debug!(
        "poll: battery={} pct={:?} status={} rate={:?}W energy={:?}Wh full={:?}Wh",
        path.display(),
        percentage,
        status,
        energy_rate,
        energy,
        energy_full,
    );

    Ok(BatteryInfo {
        name,
        energy_rate,
        percentage,
        status,
        energy,
        energy_full,
        energy_full_design,
        charge_health,
        cycle_count: meta.cycle_count,
        temperature,
        charge_limit: meta.charge_limit,
    })
}

pub async fn poll_batteries() -> Result<BatteryData, PollError> {
    tokio::task::spawn_blocking(|| {
        let mut cache = SUPPLY_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.sample(Path::new(POWER_SUPPLY_DIR), Instant::now())
    })
    .await
    .map_err(|error| {
        warn!("battery poll worker failed: {error}");
        PollError::Unreadable
    })?
}

#[cfg(test)]
fn poll_batteries_in(dir: &Path) -> Result<BatteryData, PollError> {
    let paths = collect_batteries(dir)?;
    poll_paths(&paths, read_battery_info)
}

fn poll_paths(
    paths: &[PathBuf],
    mut read: impl FnMut(&Path) -> Result<BatteryInfo, String>,
) -> Result<BatteryData, PollError> {
    let mut infos = Vec::with_capacity(paths.len());

    for path in paths {
        match read(path) {
            Ok(info) if info.has_usable_reading() => infos.push(info),
            Ok(_) => debug!("no usable readings from {}", path.display()),
            Err(error) => debug!("failed to read {}: {error}", path.display()),
        }
    }

    if infos.is_empty() {
        return Err(PollError::Unreadable);
    }

    fn total(
        mut values: impl Iterator<Item = Option<f64>>,
    ) -> Option<f64> {
        values.try_fold(0.0, |sum, value| value.map(|value| sum + value))
    }
    let energy = total(infos.iter().map(|battery| battery.energy));
    let energy_full = total(infos.iter().map(|battery| battery.energy_full));
    let energy_full_design = total(infos.iter().map(|battery| battery.energy_full_design));
    let percentage = aggregate_percentage(&infos);
    let (status, energy_rate) = aggregate_flow(&infos);

    // These are per-device properties, not totals. Multi-battery popups show
    // each battery's own value; the aggregate is only used for single batteries.
    let cycle_count = infos.iter().find_map(|battery| battery.cycle_count);
    let temperature = infos.iter().find_map(|battery| battery.temperature);
    let charge_limit = infos.first().and_then(|first| first.charge_limit).filter(|limit| {
        infos
            .iter()
            .all(|battery| battery.charge_limit == Some(*limit))
    });

    Ok(BatteryData {
        energy_rate,
        percentage,
        status,
        energy,
        energy_full,
        energy_full_design,
        cycle_count,
        temperature,
        charge_limit,
        batteries: infos,
    })
}

fn collect_batteries(dir: &Path) -> Result<Vec<PathBuf>, PollError> {
    let entries = fs::read_dir(dir).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            PollError::Absent
        } else {
            PollError::Unreadable
        }
    })?;
    let mut system = Vec::new();
    let mut peripheral = Vec::new();

    for entry in entries {
        let entry = entry.map_err(|_| PollError::Unreadable)?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        let battery_type = read_trimmed(&path, "type").unwrap_or_default();
        if battery_type != "Battery" {
            continue;
        }

        if !has_battery_readings(&path) {
            debug!(
                "skipping battery-like supply without readings: {}",
                path.display()
            );
            continue;
        }

        if is_peripheral_battery(&path) {
            debug!("skipping peripheral battery: {}", path.display());
            peripheral.push(path);
            continue;
        }

        debug!("battery found: {}", path.display());
        system.push(path);
    }

    // read_dir order is not guaranteed, and the aggregate picks the first entry
    // for per-device values like cycle count, so sort for a stable order.
    system.sort();
    peripheral.sort();

    if !system.is_empty() {
        return Ok(system);
    }

    // A machine whose only battery is a device battery (tablet, handheld) still
    // has to report something, so peripherals stand in when nothing else exists.
    if !peripheral.is_empty() {
        warn!(
            "no system battery under {}, falling back to peripheral batteries",
            dir.display()
        );
        return Ok(peripheral);
    }

    error!("no battery detected under {}", dir.display());
    Err(PollError::Absent)
}

/// A `type=Battery` supply is not necessarily the machine's battery. Two
/// independent signals mark a peripheral: the HID, Wacom, and UCSI drivers set
/// `scope` to `Device`, and HID battery nodes are always named
/// `hid-<id>-battery-<n>`. Checking either one keeps the filter working on
/// kernels that do not expose `scope` at all, as most ACPI batteries do not.
fn is_peripheral_battery(path: &Path) -> bool {
    if read_trimmed(path, "scope").unwrap_or_default() == "Device" {
        return true;
    }

    path.file_name()
        .map(|name| name.to_string_lossy().starts_with("hid-"))
        .unwrap_or(false)
}

/// A power supply tagged `Battery` is not necessarily a battery: the Apple MFi
/// fast-charge driver, for example, exposes one with no capacity or energy
/// attributes. Require at least one reading the applet can actually use.
fn has_battery_readings(path: &Path) -> bool {
    ["capacity", "energy_now", "charge_now"]
        .iter()
        .any(|attr| path.join(attr).exists())
}

/// Aggregate status across batteries, ignoring entries whose driver reports no
/// status at all. An empty one must not mask the real battery's state.
fn aggregate_status(infos: &[BatteryInfo]) -> String {
    let statuses: Vec<&str> = infos
        .iter()
        .map(|b| b.status.as_str())
        .filter(|status| !status.is_empty())
        .collect();

    if statuses.is_empty() {
        return String::new();
    }

    if statuses
        .iter()
        .all(|&status| status == "Full" || status == "Fully Charged")
    {
        return "Full".to_string();
    }

    statuses
        .iter()
        .copied()
        .find(|status| *status != "Full" && *status != "Fully Charged")
        .map(str::to_string)
        .unwrap_or_default()
}

/// Aggregate flow direction and magnitude. Two batteries can move energy in
/// opposite directions; summing raw magnitudes would overstate the net draw.
/// Mixed flows are netted with charging positive and discharging negative.
fn aggregate_flow(infos: &[BatteryInfo]) -> (String, Option<f64>) {
    let has_charging = infos.iter().any(|battery| battery.status == "Charging");
    let has_discharging = infos
        .iter()
        .any(|battery| battery.status == "Discharging");

    if has_charging && has_discharging {
        let mut net = 0.0;
        for battery in infos {
            let Some(rate) = battery.energy_rate else {
                return (aggregate_status(infos), None);
            };
            match battery.status.as_str() {
                "Charging" => net += rate,
                "Discharging" => net -= rate,
                _ => {}
            }
        }
        return if net > 0.0 {
            ("Charging".to_string(), Some(net))
        } else if net < 0.0 {
            ("Discharging".to_string(), Some(-net))
        } else {
            ("Not charging".to_string(), Some(0.0))
        };
    }

    let status = aggregate_status(infos);
    if status == "Full" || status == "Fully Charged" {
        return ("Full".to_string(), Some(0.0));
    }
    let rate = infos
        .iter()
        .try_fold(0.0, |sum, battery| battery.energy_rate.map(|rate| sum + rate));
    (status, rate)
}

/// Prefer the energy-weighted level when every battery exposes usable energy
/// values. Drivers that only publish `capacity` have no Wh readings, so fall
/// back to the mean capacity instead of rendering 0%.
fn aggregate_percentage(infos: &[BatteryInfo]) -> Option<f64> {
    let all_have_energy = infos.iter().all(|battery| {
        battery.energy_full.is_some_and(|full| full > 0.0)
            && (battery.energy.is_some_and(|energy| energy > 0.0)
                || battery.percentage == Some(0.0))
    });

    if all_have_energy {
        let energy: f64 = infos.iter().filter_map(|battery| battery.energy).sum();
        let energy_full: f64 = infos
            .iter()
            .filter_map(|battery| battery.energy_full)
            .sum();
        if energy_full > 0.0 {
            return Some(100.0 * energy / energy_full);
        }
    }

    let known: Vec<f64> = infos
        .iter()
        .filter_map(|battery| battery.percentage)
        .filter(|percentage| percentage.is_finite())
        .collect();
    if known.is_empty() {
        None
    } else {
        Some(known.iter().sum::<f64>() / known.len() as f64)
    }
}

fn read_trimmed(base: &Path, file: &str) -> Result<String, String> {
    let path = base.join(file);
    let value = fs::read_to_string(&path).map_err(|e| format!("{}: {}", path.display(), e))?;
    Ok(value.trim().to_string())
}

fn read_f64(base: &Path, file: &str) -> Result<f64, String> {
    let value = read_trimmed(base, file)?;
    let parsed = value
        .parse::<f64>()
        .map_err(|e| format!("{}: {}", base.join(file).display(), e))?;
    if parsed.is_finite() {
        Ok(parsed)
    } else {
        Err(format!("{}: non-finite value {value}", base.join(file).display()))
    }
}

fn read_energy_wh(base: &Path, file: &str) -> Result<f64, String> {
    Ok(read_f64(base, file)? / 1_000_000.0)
}

fn read_power_watts(base: &Path) -> Result<f64, String> {
    if let Ok(power_uw) = read_f64(base, "power_now") {
        return Ok(power_uw / 1_000_000.0);
    }

    let current_ua = read_f64(base, "current_now")?;
    let voltage_uv = read_f64(base, "voltage_now")?;
    Ok((current_ua * voltage_uv) / 1_000_000_000_000.0)
}

/// Drivers disagree on the sign of `power_now`. Some publish a positive
/// magnitude with the direction in `status`; macsmc publishes signed values
/// (negative while discharging) and may keep `status` at "Not charging" while
/// the battery is actually draining. Normalise to the positive-magnitude
/// convention the applet uses, and promote such a draining "Not charging"
/// state to "Discharging" so the panel shows watts and the time estimate
/// instead of "Stopped".
fn normalize_power(status: String, rate: f64) -> (String, f64) {
    if rate < 0.0 {
        let status = if status == "Not charging" || status.is_empty() {
            "Discharging".to_string()
        } else {
            status
        };
        (status, -rate)
    } else {
        (status, rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn battery(name: &str, status: &str) -> BatteryInfo {
        BatteryInfo {
            name: name.to_string(),
            status: status.to_string(),
            ..BatteryInfo::default()
        }
    }

    #[test]
    fn aggregate_status_ignores_empty_statuses() {
        let infos = [
            battery("apple_mfi_fastcharge_1-2", ""),
            battery("BAT0", "Charging"),
        ];
        assert_eq!(aggregate_status(&infos), "Charging");
    }

    #[test]
    fn aggregate_status_reports_full_when_known_batteries_are_full() {
        let infos = [
            battery("apple_mfi_fastcharge_1-2", ""),
            battery("BAT0", "Full"),
        ];
        assert_eq!(aggregate_status(&infos), "Full");
    }

    #[test]
    fn aggregate_status_is_empty_without_any_known_status() {
        assert_eq!(aggregate_status(&[battery("ghost", "")]), "");
    }

    #[test]
    fn aggregate_status_keeps_first_non_full_status() {
        let infos = [battery("BAT0", "Discharging"), battery("BAT1", "Charging")];
        assert_eq!(aggregate_status(&infos), "Discharging");
    }

    fn capacity_battery(name: &str, percentage: f64) -> BatteryInfo {
        BatteryInfo {
            name: name.to_string(),
            percentage: Some(percentage),
            ..BatteryInfo::default()
        }
    }

    fn energy_battery(name: &str, energy: f64, energy_full: f64) -> BatteryInfo {
        BatteryInfo {
            name: name.to_string(),
            energy: Some(energy),
            energy_full: Some(energy_full),
            percentage: Some(100.0 * energy / energy_full),
            ..BatteryInfo::default()
        }
    }

    #[test]
    fn aggregate_percentage_uses_capacity_when_energy_is_missing() {
        let infos = [
            capacity_battery("BAT0", 80.0),
            capacity_battery("BAT1", 40.0),
        ];
        assert!(
            (aggregate_percentage(&infos).unwrap() - 60.0).abs() < f64::EPSILON
        );
    }

    #[test]
    fn aggregate_percentage_weights_energy_by_full_capacity() {
        let infos = [
            energy_battery("BAT0", 60.0, 100.0),
            energy_battery("BAT1", 20.0, 50.0),
        ];
        let percentage = aggregate_percentage(&infos).unwrap();
        assert!((percentage - (80.0 / 150.0 * 100.0)).abs() < 0.0001);
    }

    #[test]
    fn aggregate_percentage_falls_back_when_any_energy_reading_is_missing() {
        let infos = [
            capacity_battery("BAT0", 80.0),
            energy_battery("BAT1", 25.0, 50.0),
        ];
        assert!(
            (aggregate_percentage(&infos).unwrap() - 65.0).abs() < f64::EPSILON
        );
    }

    #[test]
    fn health_percentage_is_per_battery() {
        let mut battery = energy_battery("BAT0", 40.0, 50.0);
        battery.energy_full_design = Some(50.0);
        assert!((battery.health_percentage().unwrap() - 100.0).abs() < 0.0001);

        battery.energy_full_design = Some(62.5);
        assert!((battery.health_percentage().unwrap() - 80.0).abs() < 0.0001);

        battery.energy_full_design = None;
        assert_eq!(battery.health_percentage(), None);
    }

    #[test]
    fn health_percentage_rejects_zero_design_or_full_capacity() {
        let mut battery = energy_battery("BAT0", 40.0, 50.0);

        battery.energy_full_design = Some(0.0);
        assert_eq!(battery.health_percentage(), None);

        battery.energy_full_design = Some(50.0);
        battery.energy_full = Some(0.0);
        assert_eq!(battery.health_percentage(), None);
    }

    #[test]
    fn temperature_keeps_one_decimal() {
        let dir = temp_supply("temperature");
        fs::write(dir.join("capacity"), "50").unwrap();
        fs::write(dir.join("temp"), "305").unwrap();

        let info = read_battery_info(&dir).unwrap();
        assert_eq!(info.temperature, Some(30.5));

        fs::remove_dir_all(&dir).unwrap();
    }

    fn temp_supply(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cosmic-power-monitor-test-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn battery_like_supply_without_readings_is_rejected() {
        let dir = temp_supply("ghost");
        fs::write(dir.join("type"), "Battery").unwrap();
        fs::write(dir.join("charge_type"), "Trickle").unwrap();

        assert!(!has_battery_readings(&dir));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn supply_with_any_reading_is_accepted() {
        for attr in ["capacity", "energy_now", "charge_now"] {
            let dir = temp_supply(attr);
            fs::write(dir.join("type"), "Battery").unwrap();
            fs::write(dir.join(attr), "88").unwrap();

            assert!(
                has_battery_readings(&dir),
                "{attr} should count as a reading"
            );

            fs::remove_dir_all(&dir).unwrap();
        }
    }

    fn write_supply(dir: &Path, name: &str, attrs: &[(&str, &str)]) -> PathBuf {
        let path = dir.join(name);
        fs::create_dir_all(&path).unwrap();
        for (attr, value) in attrs {
            fs::write(path.join(attr), value).unwrap();
        }
        path
    }

    #[test]
    fn derives_percentage_from_energy_when_capacity_is_missing() {
        let dir = temp_supply("energy-percentage");
        let bat = write_supply(
            &dir,
            "BAT0",
            &[("energy_now", "12500000"), ("energy_full", "50000000")],
        );
        let info = read_battery_info(&bat).unwrap();
        assert_eq!(info.percentage, Some(25.0));
        assert_eq!(info.energy, Some(12.5));
        assert_eq!(info.energy_full, Some(50.0));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_charge_health_without_voltage() {
        let dir = temp_supply("charge-health");
        let bat = write_supply(
            &dir,
            "BAT0",
            &[
                ("type", "Battery"),
                ("capacity", "24"),
                ("charge_full", "4000000"),
                ("charge_full_design", "5000000"),
            ],
        );
        for cycles in [None, Some("0")] {
            if let Some(value) = cycles {
                fs::write(bat.join("cycle_count"), value).unwrap();
            }
            assert_eq!(
                poll_batteries_in(&dir).unwrap().batteries[0].health_percentage(),
                Some(80.0)
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn poll_ignores_peripheral_battery_in_totals() {
        // Issue #21: BAT0 at 24% plus a stylus battery at 0% used to average to
        // 12%. The peripheral must not reach any total.
        let dir = temp_supply("issue-21");
        write_supply(
            &dir,
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("capacity", "24"),
                ("energy_now", "15500000"),
                ("energy_full", "65600000"),
                ("energy_full_design", "75400000"),
                ("power_now", "10600000"),
                ("cycle_count", "234"),
            ],
        );
        write_supply(
            &dir,
            "hid-0018:04F3:4307.0001-battery-7",
            &[
                ("type", "Battery"),
                ("status", "Unknown"),
                ("capacity", "0"),
                ("scope", "Device"),
            ],
        );

        let data = poll_batteries_in(&dir).unwrap();

        assert_eq!(data.batteries.len(), 1, "peripheral joined the totals");
        assert_eq!(data.batteries[0].name, "BAT0");
        assert_eq!(data.status, "Discharging");
        assert!(
            (data.percentage.unwrap() - 100.0 * 15.5 / 65.6).abs() < 0.0001
        );
        assert!((data.energy.unwrap() - 15.5).abs() < 0.0001);
        assert!((data.energy_full.unwrap() - 65.6).abs() < 0.0001);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_prefers_system_battery_over_peripheral() {
        let dir = temp_supply("prefer-system");
        let bat0 = write_supply(
            &dir,
            "BAT0",
            &[("type", "Battery"), ("capacity", "80"), ("scope", "System")],
        );
        write_supply(
            &dir,
            "hid-0018:04F3:4307.0001-battery-7",
            &[("type", "Battery"), ("capacity", "0"), ("scope", "Device")],
        );

        assert_eq!(collect_batteries(&dir).unwrap(), vec![bat0]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_falls_back_when_only_peripheral_battery_exists() {
        let dir = temp_supply("peripheral-only");
        let hid = write_supply(
            &dir,
            "hid-0018:04F3:4307.0001-battery-7",
            &[("type", "Battery"), ("capacity", "55"), ("scope", "Device")],
        );

        assert_eq!(collect_batteries(&dir).unwrap(), vec![hid]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_accepts_system_battery_without_scope_file() {
        // Most ACPI batteries expose no `scope` attribute at all.
        let dir = temp_supply("no-scope");
        let bat0 = write_supply(&dir, "BAT0", &[("type", "Battery"), ("capacity", "80")]);

        assert_eq!(collect_batteries(&dir).unwrap(), vec![bat0]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_rejects_hid_battery_without_scope_file() {
        // The name signal has to work even when `scope` is missing.
        let dir = temp_supply("hid-no-scope");
        let bat0 = write_supply(&dir, "BAT0", &[("type", "Battery"), ("capacity", "80")]);
        write_supply(
            &dir,
            "hid-0018:04F3:4307.0001-battery-7",
            &[("type", "Battery"), ("capacity", "0")],
        );

        assert_eq!(collect_batteries(&dir).unwrap(), vec![bat0]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_ignores_non_battery_supplies() {
        let dir = temp_supply("non-battery");
        write_supply(&dir, "ACAD", &[("type", "Mains"), ("online", "1")]);
        write_supply(
            &dir,
            "ucsi-source-psy-USBC000:001",
            &[("type", "USB"), ("capacity", "90"), ("scope", "System")],
        );

        assert!(collect_batteries(&dir).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_ignores_battery_like_supply_without_readings() {
        let dir = temp_supply("no-readings");
        write_supply(
            &dir,
            "apple_mfi_fastcharge_1-2",
            &[("type", "Battery"), ("charge_type", "Trickle")],
        );

        assert!(collect_batteries(&dir).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn normalize_power_handles_signed_rates() {
        let (status, rate) = normalize_power("Discharging".to_string(), -10.6);
        assert_eq!(status, "Discharging");
        assert!((rate - 10.6).abs() < f64::EPSILON);

        let (status, rate) = normalize_power("Charging".to_string(), -20.0);
        assert_eq!(status, "Charging");
        assert!((rate - 20.0).abs() < f64::EPSILON);

        let (status, rate) = normalize_power("Not charging".to_string(), -0.0);
        assert_eq!(status, "Not charging");
        assert_eq!(rate, 0.0);
    }

    #[test]
    fn signed_discharging_battery_reports_magnitude_and_time() {
        let dir = temp_supply("signed-discharging");
        write_supply(
            &dir,
            "macsmc-battery",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("capacity", "35"),
                ("energy_now", "26450000"),
                ("energy_full", "75370000"),
                ("power_now", "-44830000"),
            ],
        );

        let data = poll_batteries_in(&dir).unwrap();

        assert_eq!(data.status, "Discharging");
        assert!((data.energy_rate.unwrap() - 44.83).abs() < 0.001);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn draining_not_charging_battery_is_promoted_to_discharging() {
        let dir = temp_supply("signed-not-charging");
        write_supply(
            &dir,
            "macsmc-battery",
            &[
                ("type", "Battery"),
                ("status", "Not charging"),
                ("capacity", "60"),
                ("energy_now", "48000000"),
                ("energy_full", "80000000"),
                ("power_now", "-20000000"),
            ],
        );

        let data = poll_batteries_in(&dir).unwrap();

        assert_eq!(data.status, "Discharging");
        assert!((data.energy_rate.unwrap() - 20.0).abs() < 0.001);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_power_is_none_not_zero() {
        let dir = temp_supply("missing-power");
        write_supply(
            &dir,
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("capacity", "50"),
            ],
        );

        let data = poll_batteries_in(&dir).unwrap();

        assert_eq!(data.energy_rate, None);
        assert_eq!(data.batteries[0].energy_rate, None);
        assert_eq!(data.percentage, Some(50.0));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn charge_only_percentage_works_without_voltage() {
        let dir = temp_supply("charge-only");
        write_supply(
            &dir,
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("charge_now", "2500000"),
                ("charge_full", "10000000"),
            ],
        );

        let data = poll_batteries_in(&dir).unwrap();
        let info = &data.batteries[0];

        assert_eq!(info.percentage, Some(25.0));
        assert_eq!(data.percentage, Some(25.0));
        assert_eq!(info.energy, None);
        assert_eq!(info.energy_full, None);

        fs::remove_dir_all(&dir).unwrap();
    }

    fn flow_battery(name: &str, status: &str, watts: Option<f64>) -> BatteryInfo {
        BatteryInfo {
            name: name.to_string(),
            status: status.to_string(),
            energy_rate: watts,
            ..BatteryInfo::default()
        }
    }

    #[test]
    fn mixed_flows_are_netted_with_charging_positive() {
        let infos = [
            flow_battery("BAT0", "Charging", Some(30.0)),
            flow_battery("BAT1", "Discharging", Some(10.0)),
        ];
        let (status, rate) = aggregate_flow(&infos);
        assert_eq!(status, "Charging");
        assert_eq!(rate, Some(20.0));

        let infos = [
            flow_battery("BAT0", "Charging", Some(10.0)),
            flow_battery("BAT1", "Discharging", Some(30.0)),
        ];
        let (status, rate) = aggregate_flow(&infos);
        assert_eq!(status, "Discharging");
        assert_eq!(rate, Some(20.0));

        let infos = [
            flow_battery("BAT0", "Charging", Some(10.0)),
            flow_battery("BAT1", "Discharging", Some(10.0)),
        ];
        assert_eq!(aggregate_flow(&infos), ("Not charging".to_string(), Some(0.0)));
    }

    #[test]
    fn mixed_flows_with_an_unknown_rate_do_not_invent_a_total() {
        let infos = [
            flow_battery("BAT0", "Charging", Some(30.0)),
            flow_battery("BAT1", "Discharging", None),
        ];
        let (_status, rate) = aggregate_flow(&infos);
        assert_eq!(rate, None);
    }

    #[test]
    fn full_battery_reports_zero_watts_even_without_a_rate() {
        let infos = [flow_battery("BAT0", "Full", None)];
        assert_eq!(aggregate_flow(&infos), ("Full".to_string(), Some(0.0)));
    }

    #[test]
    fn charge_limit_is_parsed_and_validated() {
        let dir = temp_supply("charge-limit");
        let bat = write_supply(
            &dir,
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Not charging"),
                ("capacity", "80"),
                ("charge_control_end_threshold", "80"),
            ],
        );
        let info = read_battery_info(&bat).unwrap();
        assert_eq!(info.charge_limit, Some(80.0));
        assert_eq!(poll_batteries_in(&dir).unwrap().charge_limit, Some(80.0));

        for invalid in ["0", "101", "not-a-number"] {
            fs::write(bat.join("charge_control_end_threshold"), invalid).unwrap();
            let info = read_battery_info(&bat).unwrap();
            assert_eq!(info.charge_limit, None, "limit {invalid} was accepted");
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn poll_ignores_battery_with_no_usable_readings() {
        let paths = vec![PathBuf::from("BAT0")];
        let result = poll_paths(&paths, |_| Ok(BatteryInfo::default()));
        assert_eq!(result.unwrap_err(), PollError::Unreadable);
    }

    #[test]
    fn absent_battery_is_distinct_from_unreadable() {
        let dir = temp_supply("absent");
        let absent = poll_batteries_in(&dir).unwrap_err();
        assert_eq!(absent, PollError::Absent);

        let paths = vec![PathBuf::from("missing")];
        let unreadable = poll_paths(&paths, |_| Err("read failed".to_string())).unwrap_err();
        assert_eq!(unreadable, PollError::Unreadable);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn supply_cache_refreshes_topology_and_static_metadata_on_interval() {
        let dir = temp_supply("cache-topology");
        let bat0 = write_supply(
            &dir,
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("capacity", "50"),
                ("power_now", "10000000"),
                ("cycle_count", "10"),
            ],
        );
        let start = Instant::now();
        let mut cache = SupplyCache::default();

        let first = cache.sample(&dir, start).unwrap();
        assert_eq!(first.batteries.len(), 1);
        assert_eq!(first.energy_rate, Some(10.0));
        assert_eq!(first.batteries[0].cycle_count, Some(10));
        assert_eq!(first.charge_limit, None);

        // Live readings update immediately, but topology and slow metadata
        // stay cached until the refresh interval elapses.
        fs::write(bat0.join("power_now"), "20000000").unwrap();
        fs::write(bat0.join("cycle_count"), "20").unwrap();
        fs::write(bat0.join("charge_control_end_threshold"), "80").unwrap();
        write_supply(
            &dir,
            "BAT1",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("capacity", "60"),
                ("power_now", "5000000"),
            ],
        );

        let cached = cache
            .sample(&dir, start + Duration::from_secs(1))
            .unwrap();
        assert_eq!(cached.energy_rate, Some(20.0));
        assert_eq!(cached.batteries.len(), 1);
        assert_eq!(cached.batteries[0].cycle_count, Some(10));
        assert_eq!(cached.charge_limit, None);

        let refreshed = cache.sample(&dir, start + METADATA_REFRESH).unwrap();
        assert_eq!(refreshed.batteries.len(), 2);
        assert_eq!(refreshed.batteries[0].cycle_count, Some(20));
        assert_eq!(refreshed.batteries[0].charge_limit, Some(80.0));
        // BAT1 has no threshold, so the aggregate does not claim one.
        assert_eq!(refreshed.charge_limit, None);
        assert_eq!(refreshed.energy_rate, Some(25.0));

        fs::remove_dir_all(&dir).unwrap();
    }
}
