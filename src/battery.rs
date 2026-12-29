use std::fs;
use std::path::{Path, PathBuf};

use log::{debug, error, warn};

const POWER_SUPPLY_DIR: &str = "/sys/class/power_supply";

#[derive(Debug, Clone, Default)]
pub struct BatteryInfo {
    pub name: String,
    pub energy_rate: f64,
    pub percentage: f64,
    pub status: String,
    pub energy: f64,
    pub energy_full: f64,
    /// Optional: not every driver exposes energy_full_design.
    pub energy_full_design: Option<f64>,
    pub(crate) charge_health: Option<f64>,
    /// Optional: kernel reports cycles as an integer, absent on many devices.
    pub cycle_count: Option<u64>,
    /// Optional: degrees C, the kernel reports tenths of a degree.
    pub temperature: Option<f64>,
}

impl BatteryInfo {
    /// Capacity-based health for this specific battery. Kept per-device so a
    /// multi-battery machine never attributes one battery's ratio to another.
    pub fn health_percentage(&self) -> Option<f64> {
        let design = self.energy_full_design.unwrap_or_default();
        if design <= 0.0 || self.energy_full <= 0.0 {
            return self.charge_health;
        }
        Some(self.energy_full / design * 100.0)
    }
}

#[derive(Debug, Clone, Default)]
pub struct BatteryData {
    pub energy_rate: f64,
    pub percentage: f64,
    pub status: String,
    pub time_to_empty: i64,
    pub time_to_full: i64,
    pub energy: f64,
    pub energy_full: f64,
    pub energy_full_design: Option<f64>,
    pub cycle_count: Option<u64>,
    pub temperature: Option<f64>,
    pub batteries: Vec<BatteryInfo>,
}

fn read_battery_info(path: &Path) -> Result<BatteryInfo, String> {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let status = read_trimmed(path, "status").unwrap_or_default();
    let energy = read_energy_wh(path, "energy_now").ok();
    let energy_full = read_energy_wh(path, "energy_full").ok();
    let percentage = read_f64(path, "capacity")
        .ok()
        .or_else(|| {
            let (now, full) = energy.zip(energy_full)?;
            (full > 0.0).then(|| now / full * 100.0)
        })
        .unwrap_or(0.0);

    let energy = energy
        .or_else(|| read_charge_as_energy_wh(path, "charge_now").ok())
        .unwrap_or(0.0);
    let energy_full = energy_full
        .or_else(|| read_charge_as_energy_wh(path, "charge_full").ok())
        .unwrap_or(0.0);
    let (status, energy_rate) = normalize_power(status, read_power_watts(path).unwrap_or(0.0));

    // Optional attributes. Never `?` these: a driver missing one of them must
    // still report its battery, just without the values that depend on it.
    let energy_full_design = read_energy_wh(path, "energy_full_design").ok();
    let charge_health = if energy_full_design.is_some_and(|d| d > 0.0) && energy_full > 0.0 {
        None
    } else {
        read_f64(path, "charge_full")
            .ok()
            .zip(read_f64(path, "charge_full_design").ok())
            .filter(|(full, design)| *full > 0.0 && *design > 0.0)
            .map(|(full, design)| full / design * 100.0)
    };
    let cycle_count = read_trimmed(path, "cycle_count")
        .ok()
        .and_then(|v| v.parse().ok());
    let temperature = read_f64(path, "temp").ok().map(|t| t / 10.0);

    debug!(
        "poll: battery={} {:.1}% status={} rate={:.3}W energy={:.2}Wh full={:.2}Wh",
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
        cycle_count,
        temperature,
    })
}

pub async fn poll_batteries() -> Result<BatteryData, String> {
    poll_batteries_in(Path::new(POWER_SUPPLY_DIR))
}

fn poll_batteries_in(dir: &Path) -> Result<BatteryData, String> {
    let paths = collect_batteries(dir)?;
    let mut infos = Vec::with_capacity(paths.len());

    for path in &paths {
        match read_battery_info(path) {
            Ok(info) => infos.push(info),
            Err(e) => warn!("failed to read {}: {}", path.display(), e),
        }
    }

    if infos.is_empty() {
        return Err("No battery data readable".to_string());
    }

    let energy: f64 = infos.iter().map(|b| b.energy).sum();
    let energy_full: f64 = infos.iter().map(|b| b.energy_full).sum();
    let energy_rate: f64 = infos.iter().map(|b| b.energy_rate).sum();
    let percentage = aggregate_percentage(&infos);

    let status = aggregate_status(&infos);

    let (time_to_empty, time_to_full) = estimate_times(&status, energy, energy_full, energy_rate);

    // Design capacity only counts when every battery reports one, so a partial
    // set never yields a health figure built on half the inputs.
    let energy_full_design = infos.iter().try_fold(0.0, |acc, b| {
        b.energy_full_design.map(|d| acc + d)
    });

    // These are per-device properties, not totals, so the first battery that
    // reports one wins.
    let cycle_count = infos.iter().find_map(|b| b.cycle_count);
    let temperature = infos.iter().find_map(|b| b.temperature);

    Ok(BatteryData {
        energy_rate,
        percentage,
        status,
        time_to_empty,
        time_to_full,
        energy,
        energy_full,
        energy_full_design,
        cycle_count,
        temperature,
        batteries: infos,
    })
}

fn collect_batteries(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = fs::read_dir(dir).map_err(|e| e.to_string())?;
    let mut system = Vec::new();
    let mut peripheral = Vec::new();

    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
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
    Err("No battery detected".to_string())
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

/// Prefer the energy-weighted level when every battery exposes usable energy
/// values. Drivers that only publish `capacity` have no Wh readings, so fall
/// back to the mean capacity instead of rendering 0%.
fn aggregate_percentage(infos: &[BatteryInfo]) -> f64 {
    let all_have_energy = infos.iter().all(|b| {
        b.energy_full > 0.0 && (b.energy > 0.0 || b.percentage <= 0.0)
    });

    if all_have_energy {
        let energy: f64 = infos.iter().map(|b| b.energy).sum();
        let energy_full: f64 = infos.iter().map(|b| b.energy_full).sum();
        if energy_full > 0.0 {
            return 100.0 * energy / energy_full;
        }
    }

    let mut total = 0.0;
    let mut count = 0_u32;
    for battery in infos {
        if battery.percentage.is_finite() {
            total += battery.percentage;
            count += 1;
        }
    }

    if count > 0 {
        total / f64::from(count)
    } else {
        0.0
    }
}

fn estimate_times(status: &str, energy: f64, energy_full: f64, energy_rate: f64) -> (i64, i64) {
    if energy_rate <= 0.0 {
        return (0, 0);
    }

    match status {
        "Discharging" => (((energy / energy_rate) * 3600.0) as i64, 0),
        "Charging" => (0, (((energy_full - energy).max(0.0) / energy_rate) * 3600.0) as i64),
        _ => (0, 0),
    }
}

fn read_trimmed(base: &Path, file: &str) -> Result<String, String> {
    let path = base.join(file);
    let value = fs::read_to_string(&path).map_err(|e| format!("{}: {}", path.display(), e))?;
    Ok(value.trim().to_string())
}

fn read_f64(base: &Path, file: &str) -> Result<f64, String> {
    read_trimmed(base, file)?
        .parse::<f64>()
        .map_err(|e| format!("{}: {}", base.join(file).display(), e))
}

fn read_energy_wh(base: &Path, file: &str) -> Result<f64, String> {
    Ok(read_f64(base, file)? / 1_000_000.0)
}

fn read_charge_as_energy_wh(base: &Path, file: &str) -> Result<f64, String> {
    let charge_ua_h = read_f64(base, file)?;
    let voltage_uv = read_f64(base, "voltage_now")?;

    Ok((charge_ua_h * voltage_uv) / 1_000_000_000_000.0)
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
            percentage,
            ..BatteryInfo::default()
        }
    }

    fn energy_battery(name: &str, energy: f64, energy_full: f64) -> BatteryInfo {
        BatteryInfo {
            name: name.to_string(),
            energy,
            energy_full,
            percentage: 100.0 * energy / energy_full,
            ..BatteryInfo::default()
        }
    }

    #[test]
    fn aggregate_percentage_uses_capacity_when_energy_is_missing() {
        let infos = [
            capacity_battery("BAT0", 80.0),
            capacity_battery("BAT1", 40.0),
        ];
        assert!((aggregate_percentage(&infos) - 60.0).abs() < f64::EPSILON);
    }

    #[test]
    fn aggregate_percentage_weights_energy_by_full_capacity() {
        let infos = [
            energy_battery("BAT0", 60.0, 100.0),
            energy_battery("BAT1", 20.0, 50.0),
        ];
        let percentage = aggregate_percentage(&infos);
        assert!((percentage - (80.0 / 150.0 * 100.0)).abs() < 0.0001);
    }

    #[test]
    fn aggregate_percentage_falls_back_when_any_energy_reading_is_missing() {
        let infos = [
            capacity_battery("BAT0", 80.0),
            energy_battery("BAT1", 25.0, 50.0),
        ];
        assert!((aggregate_percentage(&infos) - 65.0).abs() < f64::EPSILON);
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
        battery.energy_full = 0.0;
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
        assert_eq!(info.percentage, 25.0);
        assert_eq!(info.energy, 12.5);
        assert_eq!(info.energy_full, 50.0);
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
        assert!((data.percentage - 100.0 * 15.5 / 65.6).abs() < 0.0001);
        assert!((data.energy - 15.5).abs() < 0.0001);
        assert!((data.energy_full - 65.6).abs() < 0.0001);
        assert!(data.time_to_empty > 0, "time to empty needs a real status");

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
        assert!((data.energy_rate - 44.83).abs() < 0.001);
        assert!(data.time_to_empty > 0, "signed discharge needs an estimate");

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
        assert!((data.energy_rate - 20.0).abs() < 0.001);
        assert!(data.time_to_empty > 0, "draining battery needs an estimate");

        fs::remove_dir_all(&dir).unwrap();
    }
}
