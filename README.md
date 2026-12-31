[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Version](https://img.shields.io/badge/version-3.0.0-blue)

# Power Monitor for the COSMIC Desktop

See your battery watts in the panel. Charge rate, discharge rate, time remaining at a glance.

If this saves you guesswork, star the repo.

## Screenshots

| Charging | Discharging |
|----------|-------------|
| ![Charging](screenshots/charge.png) | ![Discharging](screenshots/discharge.png) |

![Panel](screenshots/panel.png)

## What it does

- Panel shows a theme-aware battery glyph and watts: `-12.7W(2h 10m)` discharging, `+26.5W(1h 36m)` charging, `✓ Full` when fully charged
- Popup displays percentage, status, charge/discharge rate, a signed 30-minute power trend with hover readout, capacity, per-battery bars, health, charge limit when supported, and smoothed time remaining
- Polls `/sys/class/power_supply` up to 4 times per second while active, then backs off when no battery is present or readings stay unreadable
- Caches topology and static battery metadata between refreshes, keeping the active loop to live readings
- Shows `—` for readings the driver does not expose instead of inventing 0% or 0 W; keeps the last good reading and history through transient failures

## Install

### Flatpak (recommended)

```bash
flatpak remote-add --if-not-exists --user cosmic https://apt.pop-os.org/cosmic/cosmic.flatpakrepo
flatpak install --user cosmic io.github.AceMythos.cosmic-ext-applet-power-monitor
```

### Build from source

```bash
# Install system deps
sudo apt install libxkbcommon-dev libfontconfig-dev libfreetype-dev libexpat1-dev cmake pkgconf

# Build
. "$HOME/.cargo/env"
cargo build --release

# Install
sudo install -Dm0755 target/release/cosmic-power-monitor /usr/bin/cosmic-power-monitor
sudo install -Dm0644 resources/io.github.AceMythos.cosmic-ext-applet-power-monitor.desktop \
    /usr/share/applications/
sudo install -Dm0644 resources/io.github.AceMythos.cosmic-ext-applet-power-monitor.svg \
    /usr/share/icons/hicolor/scalable/apps/
sudo install -Dm0644 resources/io.github.AceMythos.cosmic-ext-applet-power-monitor.metainfo.xml \
    /usr/share/metainfo/
```

Then add **Power Monitor** to your panel via COSMIC Settings -> Desktop -> Panel -> Add applet.

## How the reading works

The applet reads `power_now` from the kernel power-supply interface in `/sys/class/power_supply/`. It aggregates every **system** battery the kernel reports as `type=Battery` that exposes a battery reading (`capacity`, `energy_now`, or `charge_now`), summing their energy and power. Peripheral batteries (stylus, headset, gamepad) are skipped: drivers mark them with `scope=Device` or name them `hid-<id>-battery-<n>`, and counting a 0% peripheral would drag the panel reading down. If a machine reports only peripheral batteries, the applet falls back to those instead of reporting nothing. If `power_now` is unavailable, it derives watts from `current_now * voltage_now`.

The number is battery charge/discharge power, not total system draw. If batteries move energy in opposite directions, charging and discharging are netted rather than added together. The label shows `—` when no rate is available, `✓ Full` when fully charged, and `Stopped` when the battery reports no power while charging or not charging. Active polling runs every 250ms while watts are displayed or the popup is open, every 5s for percentage-only panel mode, and every 5s when no battery is present or readings are stale.

## Debugging / Logs

The applet logs to stderr using the `log` crate. When running as a Flatpak under
COSMIC, stderr lands in the user journal:

```bash
# Live log stream (INFO and above)
journalctl --user -f | grep -i power
```

When running from source, logs appear directly in the terminal. Default level is
`info`; use `RUST_LOG=debug cargo build && ./target/release/cosmic-power-monitor`
for verbose detail (per-poll readings, battery selection) or `RUST_LOG=warn` for
errors only.

## Requirements

- Pop!_OS 24.04+ with COSMIC desktop
- Rust toolchain (for source builds): `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`

## License

MIT
