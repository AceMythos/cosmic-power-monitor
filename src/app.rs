use cosmic::app::Core;
use cosmic::cosmic_config::{Config, CosmicConfigEntry};
use cosmic::iced::core::animation::{Animation, Easing};
use cosmic::iced::mouse;
use cosmic::iced::platform_specific::shell::commands::popup::{destroy_popup, get_popup};
use cosmic::iced::window::Id;
use cosmic::iced::{Length, Limits, Subscription};
use cosmic::widget::{
    button, canvas, column, container, divider, row, segmented_button, segmented_control, text,
    toggler,
};
use cosmic::{Action, Element, Task, Theme};
use cosmic::iced::Color;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::battery;
use crate::config::{PanelDisplay, PowerMonitorConfig};
use crate::fl;

const ID: &str = "io.github.AceMythos.cosmic-ext-applet-power-monitor";

/// Poll cadence, read fresh by the subscription on every tick so a mode change
/// takes effect without tearing down and rebuilding the subscription.
static POLL_MS: AtomicU64 = AtomicU64::new(FAST_POLL_MS);

/// Rendered when the selected mode has no reading to show, so the panel entry
/// stays wide enough to click.
const EMPTY_LABEL: &str = "—";

/// Watts move fast enough to need a tight loop; charge level does not.
const FAST_POLL_MS: u64 = 250;
const SLOW_POLL_MS: u64 = 5_000;
const NO_BATTERY_POLL_MS: u64 = 5_000;

/// How much battery-power history the popup trend covers.
const HISTORY_WINDOW: Duration = Duration::from_secs(30 * 60);
/// A chart needs more than two samples right after launch; hold the message
/// until there is at least half a minute of real data.
const TREND_MIN_SPAN: Duration = Duration::from_secs(30);
const TREND_BUCKETS: usize = 48;

/// Consecutive failed polls tolerated before the UI admits the reading is
/// stale or the battery is gone. One failed sysfs read must not erase history.
const POLL_FAILURE_GRACE: u32 = 3;
/// Longer gaps are unobserved time, not a constant wattage between samples.
const MAX_WEIGHTED_GAP_SECS: f64 = 12.0;
/// Time constant for the ETA power average. Keeps the estimate calm without
/// delaying the live wattage readout.
const ETA_TIME_CONSTANT_SECS: f64 = 4.0;

/// Charging fill pulse: one smooth brightness breath per cycle, ticked at
/// 25 fps only while a battery indicator is visible.
const PULSE_TICK_MS: u64 = 40;
const PULSE_PERIOD: Duration = Duration::from_millis(1_700);
/// Peak blend of the fill toward white at the top of a pulse.
const PULSE_STRENGTH: f32 = 0.30;

/// Fixed two-tone charging bolt: near-white core plus a translucent black edge.
/// One of the two always contrasts: core against the dark-theme track and the
/// dark light-theme fills, edge against the bright dark-theme fills and the
/// light-theme track.
const BOLT_CORE_COLOR: Color = Color {
    r: 0.949,
    g: 0.961,
    b: 0.953,
    a: 1.0,
};
const BOLT_EDGE_COLOR: Color = Color {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 0.65,
};

/// One plotted bucket. Positive watts mean charging, negative mean
/// discharging, and `at` is the average sample time in that bucket.
#[derive(Clone, Copy, Debug, PartialEq)]
struct TrendPoint {
    at: Instant,
    signed_watts: f32,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct TrendSnapshot {
    points: Vec<Option<TrendPoint>>,
    span: Duration,
    bucket_span: Duration,
    /// Time-weighted average magnitude and raw peak, both over real samples.
    stats: Option<(f32, f32)>,
}

/// A bounded ring of signed battery-power samples. Downsampling and statistics
/// happen on sample arrival, not on every popup paint or charging-pulse frame.
#[derive(Default)]
struct PowerHistory {
    samples: VecDeque<TrendPoint>,
    snapshot: TrendSnapshot,
}

impl PowerHistory {
    fn push(&mut self, at: Instant, signed_watts: f64) {
        if !signed_watts.is_finite() {
            return;
        }
        let cutoff = at.checked_sub(HISTORY_WINDOW).unwrap_or(at);
        self.samples.push_back(TrendPoint {
            at,
            signed_watts: signed_watts as f32,
        });
        while self
            .samples
            .front()
            .is_some_and(|sample| sample.at < cutoff)
        {
            self.samples.pop_front();
        }
        self.rebuild(at);
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.snapshot = TrendSnapshot::default();
    }

    fn snapshot(&self) -> &TrendSnapshot {
        &self.snapshot
    }

    fn rebuild(&mut self, now: Instant) {
        let Some(first) = self.samples.front().map(|sample| sample.at) else {
            self.snapshot = TrendSnapshot::default();
            return;
        };
        let cutoff = now.checked_sub(HISTORY_WINDOW).unwrap_or(now);
        let start = first.max(cutoff);
        let span = now.saturating_duration_since(start).min(HISTORY_WINDOW);
        let stats = history_stats(&self.samples, cutoff, now);

        if self.samples.len() < 2
            || span < TREND_MIN_SPAN
            || TREND_BUCKETS == 0
        {
            self.snapshot = TrendSnapshot {
                points: Vec::new(),
                span,
                bucket_span: Duration::ZERO,
                stats,
            };
            return;
        }

        let bucket_span = span.as_secs_f64() / TREND_BUCKETS as f64;
        if bucket_span <= 0.0 {
            self.snapshot = TrendSnapshot {
                points: Vec::new(),
                span,
                bucket_span: Duration::ZERO,
                stats,
            };
            return;
        }

        let mut sums = [0.0_f64; TREND_BUCKETS];
        let mut times = [0.0_f64; TREND_BUCKETS];
        let mut counts = [0_u32; TREND_BUCKETS];
        for sample in &self.samples {
            if sample.at < start || sample.at > now {
                continue;
            }
            let offset = sample.at.saturating_duration_since(start).as_secs_f64();
            let index = ((offset / bucket_span).floor() as usize).min(TREND_BUCKETS - 1);
            sums[index] += f64::from(sample.signed_watts);
            times[index] += offset;
            counts[index] += 1;
        }

        let points = (0..TREND_BUCKETS)
            .map(|index| {
                (counts[index] > 0).then(|| TrendPoint {
                    at: start
                        + Duration::from_secs_f64(times[index] / f64::from(counts[index])),
                    signed_watts: (sums[index] / f64::from(counts[index])) as f32,
                })
            })
            .collect();
        self.snapshot = TrendSnapshot {
            points,
            span,
            bucket_span: Duration::from_secs_f64(bucket_span),
            stats,
        };
    }
}

/// Integrate each sample over the time until the next one. A gap larger than
/// [`MAX_WEIGHTED_GAP_SECS`] is skipped instead of pretending power held
/// constant while polling was stopped.
fn history_stats(
    samples: &VecDeque<TrendPoint>,
    cutoff: Instant,
    now: Instant,
) -> Option<(f32, f32)> {
    let mut weighted = 0.0_f64;
    let mut covered = 0.0_f64;
    let mut peak = 0.0_f32;

    for sample in samples {
        if sample.at < cutoff || sample.at > now {
            continue;
        }
        peak = peak.max(sample.signed_watts.abs());
    }
    for pair in samples.as_slices().0.windows(2).chain(
        samples
            .as_slices()
            .1
            .windows(2),
    ) {
        let (a, b) = (pair[0], pair[1]);
        if a.at < cutoff || b.at > now {
            continue;
        }
        let seconds = b.at.saturating_duration_since(a.at).as_secs_f64();
        if seconds > 0.0 && seconds <= MAX_WEIGHTED_GAP_SECS {
            weighted += f64::from(a.signed_watts.abs()) * seconds;
            covered += seconds;
        }
    }
    // `as_slices()` splits wrap-around once; bridge the two halves in order.
    let (front, back) = samples.as_slices();
    if let (Some(a), Some(b)) = (front.last(), back.first()) {
        let seconds = b.at.saturating_duration_since(a.at).as_secs_f64();
        if a.at >= cutoff
            && b.at <= now
            && seconds > 0.0
            && seconds <= MAX_WEIGHTED_GAP_SECS
        {
            weighted += f64::from(a.signed_watts.abs()) * seconds;
            covered += seconds;
        }
    }

    if covered > 0.0 {
        Some(((weighted / covered) as f32, peak))
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PollFailure {
    /// Below the grace threshold: keep showing the last good reading.
    Keep,
    /// Repeatedly unreadable while a battery exists: keep history, mark stale.
    Stale,
    /// Repeatedly absent: the battery really is gone, so clear the popup.
    Absent,
}

#[derive(Default)]
struct PollTracker {
    failures: u32,
}

impl PollTracker {
    fn fail(&mut self, absent: bool) -> PollFailure {
        self.failures = self.failures.saturating_add(1);
        if self.failures < POLL_FAILURE_GRACE {
            PollFailure::Keep
        } else if absent {
            PollFailure::Absent
        } else {
            PollFailure::Stale
        }
    }

    fn succeed(&mut self) {
        self.failures = 0;
    }

    fn backed_off(&self) -> bool {
        self.failures >= POLL_FAILURE_GRACE
    }
}

/// Smoothed power used only for the time estimate. The live wattage still
/// comes from the raw sample, and changing direction resets the average.
#[derive(Default)]
struct EtaSmoother {
    direction: String,
    watts: Option<f64>,
    last_at: Option<Instant>,
}

impl EtaSmoother {
    fn update(
        &mut self,
        at: Instant,
        status: &str,
        watts: Option<f64>,
        energy: Option<f64>,
        energy_full: Option<f64>,
    ) -> (i64, i64) {
        let direction_ok = matches!(status, "Charging" | "Discharging");
        let Some(watts) = watts.filter(|watts| *watts > 0.0).filter(|_| direction_ok) else {
            self.direction.clear();
            self.watts = None;
            self.last_at = None;
            return (0, 0);
        };

        if self.direction != status || self.watts.is_none() {
            self.direction = status.to_string();
            self.watts = Some(watts);
        } else {
            let current = self.watts.unwrap_or(watts);
            let elapsed = self
                .last_at
                .map_or(0.0, |last| at.saturating_duration_since(last).as_secs_f64());
            let alpha = if elapsed > 0.0 {
                1.0 - (-elapsed / ETA_TIME_CONSTANT_SECS).exp()
            } else {
                0.0
            };
            self.watts = Some(current + alpha * (watts - current));
        }
        self.last_at = Some(at);
        let smoothed = self.watts.unwrap_or(watts);
        if smoothed <= 0.0 {
            return (0, 0);
        }

        match status {
            "Discharging" => energy.map_or((0, 0), |energy| {
                (((energy / smoothed) * 3600.0) as i64, 0)
            }),
            "Charging" => energy_full.map_or((0, 0), |full| {
                let remaining = (full - energy.unwrap_or(0.0)).max(0.0);
                (0, ((remaining / smoothed) * 3600.0) as i64)
            }),
            _ => (0, 0),
        }
    }
}

pub struct PowerMonitor {
    core: Core,
    popup: Option<Id>,
    watts: Option<f64>,
    display_watts: Animation<f32>,
    percentage: Option<f64>,
    status: String,
    time_to_empty: i64,
    time_to_full: i64,
    energy: Option<f64>,
    energy_full: Option<f64>,
    energy_full_design: Option<f64>,
    cycle_count: Option<u64>,
    temperature: Option<f64>,
    charge_limit: Option<f64>,
    stale: bool,
    poll_tracker: PollTracker,
    eta: EtaSmoother,
    no_battery: bool,
    config: PowerMonitorConfig,
    config_handler: Option<Config>,
    display_modes: segmented_button::SingleSelectModel,
    batteries: Vec<battery::BatteryInfo>,
    history: PowerHistory,
    /// Fill brightness pulse in `0.0..=1.0`; stays 0 unless charging.
    pulse: f32,
    pulse_started: Option<Instant>,
}

impl Default for PowerMonitor {
    fn default() -> Self {
        Self {
            core: Core::default(),
            popup: None,
            watts: None,
            display_watts: Animation::new(0.0)
                .duration(Duration::from_millis(200))
                .easing(Easing::EaseOutCubic),
            percentage: None,
            status: String::new(),
            time_to_empty: 0,
            time_to_full: 0,
            energy: None,
            energy_full: None,
            energy_full_design: None,
            cycle_count: None,
            temperature: None,
            charge_limit: None,
            stale: false,
            poll_tracker: PollTracker::default(),
            eta: EtaSmoother::default(),
            no_battery: false,
            config: PowerMonitorConfig::default(),
            config_handler: None,
            display_modes: segmented_button::SingleSelectModel::default(),
            batteries: Vec::new(),
            history: PowerHistory::default(),
            pulse: 0.0,
            pulse_started: None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Message {
    TogglePopup,
    PopupClosed(Id),
    Update(battery::BatteryData),
    PollFailed { absent: bool },
    PulseTick,
    DisplayModeSelected(segmented_button::Entity),
    PanelIconToggled(bool),
    ConfigUpdated(PowerMonitorConfig),
}

impl PowerMonitor {
    /// Wattage at the precision the reading warrants: tenths above 1W,
    /// hundredths above 0.1W, thousandths below that, so an idle battery does
    /// not render a stream of zeros.
    fn format_watts_value(w: f64) -> String {
        if w >= 1.0 {
            format!("{:.1}", w)
        } else if w >= 0.1 {
            format!("{:.2}", w)
        } else {
            format!("{:.3}", w)
        }
    }

    fn format_watts(w: f64) -> String {
        format!("{}W", Self::format_watts_value(w))
    }

    /// Same value with a space before the unit, for the popup status line where
    /// the wattage reads on its own rather than inside a panel estimate.
    fn format_watts_labeled(w: f64) -> String {
        format!("{} W", Self::format_watts_value(w))
    }

    fn format_power_string(&self, watts: Option<f64>, with_time: bool) -> String {
        if self.no_battery {
            return String::new();
        }
        if matches!(self.status.as_str(), "Full" | "Fully Charged") {
            return fl!("panel-full").to_string();
        }
        let Some(watts) = watts else {
            // The driver did not report a rate. A dash is more honest than
            // calling it zero or guessing a direction.
            return EMPTY_LABEL.to_string();
        };
        if watts <= 0.0 {
            if self.status == "Charging" || self.status == "Not charging" {
                return fl!("panel-stopped").to_string();
            }
            return String::new();
        }
        let sign = if self.status == "Charging" { "+" } else { "-" };
        let time = match self.status.as_str() {
            "Charging" if with_time && self.time_to_full > 0 => {
                format!("({})", Self::format_time(self.time_to_full))
            }
            "Discharging" if with_time && self.time_to_empty > 0 => {
                format!("({})", Self::format_time(self.time_to_empty))
            }
            _ => String::new(),
        };
        format!("{}{}{}", sign, Self::format_watts(watts), time)
    }

    /// A label/value row with the label filling the width, so every value in the
    /// popup shares one right edge. The value carries more weight than its label
    /// at the same size, so measurements read first without competing with the
    /// percentage above them.
    fn detail_row<'a>(
        label: impl Into<std::borrow::Cow<'a, str>> + 'a,
        value: String,
    ) -> Element<'a, Message> {
        row![
            text::body(label).width(Length::Fill),
            text::body(value).font(cosmic::font::semibold()),
        ]
        .spacing(cosmic::theme::spacing().space_xxs)
        .align_y(cosmic::iced::core::Alignment::Center)
        .into()
    }

    fn panel_footer(&self) -> Element<'_, Message> {
        let spacing = cosmic::theme::spacing();
        let title = text::body(fl!("panel-display")).font(cosmic::font::semibold());
        let header: Element<Message> = if self.core.applet.is_horizontal() {
            row![
                title,
                container(
                    toggler(self.config.show_panel_icon)
                        .label(fl!("panel-icon"))
                        .on_toggle(Message::PanelIconToggled)
                        .size(20.0)
                        .text_size(12.0)
                        .spacing(6.0),
                )
                .width(Length::Fill)
                .align_x(cosmic::iced::core::Alignment::End),
            ]
            .align_y(cosmic::iced::core::Alignment::Center)
            .into()
        } else {
            title.into()
        };

        column![
            divider::horizontal::default(),
            header,
            segmented_control::horizontal(&self.display_modes)
                .on_activate(Message::DisplayModeSelected),
        ]
        .spacing(spacing.space_xxs)
        .into()
    }

    fn trend(&self) -> Element<'_, Message> {
        let snapshot = self.history.snapshot();
        let span = snapshot.span;
        let window_label = if span >= HISTORY_WINDOW || span.is_zero() {
            fl!("trend-window")
        } else {
            Self::format_time(span.as_secs() as i64)
        };
        let title = match self.status.as_str() {
            "Charging" => fl!("charge-rate"),
            "Discharging" => fl!("discharge-rate"),
            _ => fl!("trend-title"),
        };
        let live_watts = self.watts.map_or_else(
            || format!("{} W", EMPTY_LABEL),
            |watts| Self::format_watts_labeled(watts.abs()),
        );
        let mut chart = column![row![
            text::body(title)
                .font(cosmic::font::semibold())
                .width(Length::Fill),
            text::title4(live_watts),
        ]
        .align_y(cosmic::iced::core::Alignment::Center),]
        .spacing(cosmic::theme::spacing().space_xxs);

        if snapshot.points.iter().flatten().count() >= 2 {
            chart = chart.push(
                canvas::Canvas::<TrendChart, Message, Theme>::new(TrendChart {
                    points: snapshot.points.clone(),
                    bucket_span: snapshot.bucket_span,
                })
                .width(Length::Fill)
                .height(Length::Fixed(if self.batteries.len() > 1 { 72.0 } else { 104.0 })),
            );
            if let Some((avg, peak)) = snapshot.stats {
                chart = chart.push(row![
                    text::caption(window_label).width(Length::Fill),
                    text::caption(format!("{} {avg:.1} W", fl!("trend-average")))
                        .width(Length::Fill),
                    text::caption(format!("{} {peak:.1} W", fl!("trend-peak"))),
                ]);
            }
        } else {
            chart = chart.push(
                container(text::caption(fl!("trend-collecting")))
                    .width(Length::Fill)
                    .padding([cosmic::theme::spacing().space_s, 0]),
            );
        }
        chart.into()
    }

    fn popup_body(&self, theme: &Theme) -> Element<'_, Message> {
        let spacing = cosmic::theme::spacing();
        let gap = if self.batteries.len() > 1 {
            spacing.space_xxs
        } else {
            spacing.space_xs
        };
        let mut content = column::with_capacity(8).spacing(gap);
        if self.no_battery {
            content = content.push(
                container(
                    column![
                        text::title3(fl!("no-battery")),
                        text::caption(fl!("no-battery-caption")),
                    ]
                    .spacing(4)
                    .align_x(cosmic::iced::core::Alignment::Center),
                )
                .padding([32, 12])
                .width(Length::Fill),
            );
            return container(content.push(self.panel_footer()))
                .padding(spacing.space_s)
                .into();
        }

        let percentage = self.percentage.map_or(0.0, |percentage| (percentage / 100.0) as f32);
        let signal = if self.status == "Charging" && percentage > 0.20 {
            theme.cosmic().accent_color().into()
        } else {
            battery_fill_color(theme, percentage)
        };
        let battery_icon = canvas::Canvas::<BatteryIcon, Message, Theme>::new(BatteryIcon {
            percentage,
            signal,
            pulse: self.pulse,
        })
        .width(Length::Fixed(106.0))
        .height(Length::Fixed(48.0));

        let percentage_label = self
            .percentage
            .map_or_else(|| EMPTY_LABEL.to_string(), |percentage| format!("{percentage:.0}%"));
        let mut summary = column![
            text::body(localize_status(&self.status))
                .font(cosmic::font::semibold())
                .class(signal),
            text::title1(percentage_label).size(46),
        ]
        .width(Length::Fill);
        let estimate = match self.status.as_str() {
            "Charging" if !self.stale && self.time_to_full > 0 => Some(fl!(
                "until-full",
                time = Self::format_time(self.time_to_full)
            )),
            "Discharging" if !self.stale && self.time_to_empty > 0 => Some(fl!(
                "remaining",
                time = Self::format_time(self.time_to_empty)
            )),
            _ => None,
        };
        if let Some(estimate) = estimate {
            summary = summary.push(text::body(estimate));
        }
        if self.stale {
            summary = summary.push(text::caption(fl!("readings-paused")));
        } else if self.status == "Not charging"
            && self.charge_limit.is_some_and(|limit| {
                self.percentage.is_some_and(|percentage| percentage >= limit - 1.0)
            })
        {
            summary = summary.push(text::caption(fl!("charge-limit-reached")));
        }
        content = content
            .push(row![summary, battery_icon].align_y(cosmic::iced::core::Alignment::Center))
            .push(divider::horizontal::default())
            .push(self.trend());

        if self.batteries.len() > 1 {
            let mut batteries =
                column![text::body(fl!("batteries")).font(cosmic::font::semibold())]
                    .spacing(spacing.space_xxs);
            for battery in &self.batteries {
                let battery_percentage = battery.percentage.unwrap_or(0.0);
                let status_label = localize_status(&battery.status);
                let status = match (battery.energy_rate, status_label.is_empty()) {
                    (Some(rate), _) if rate > 0.0 => {
                        let sign = if battery.status == "Charging" { "+" } else { "-" };
                        format!(
                            "{} \u{b7} {}{}",
                            status_label,
                            sign,
                            Self::format_watts_labeled(rate)
                        )
                    }
                    (_, false) => status_label,
                    (_, true) => EMPTY_LABEL.to_string(),
                };

                let mut details: Vec<String> = Vec::new();
                if let (Some(energy), Some(full)) = (battery.energy, battery.energy_full) {
                    details.push(format!("{energy:.1} / {full:.1} Wh"));
                }
                if let Some(health) = battery.health_percentage() {
                    details.push(format!("{} {health:.0}%", fl!("health-short")));
                }
                if let Some(temp) = battery.temperature {
                    details.push(Self::format_temperature(temp));
                }
                if let Some(cycles) = battery.cycle_count {
                    details.push(format!("{} {cycles}", fl!("cycle-count")));
                }
                if let Some(limit) = battery.charge_limit {
                    details.push(format!("{} {limit:.0}%", fl!("charge-limit")));
                }

                let mut block = column![
                    row![
                        text::body(&battery.name).font(cosmic::font::semibold()),
                        container(text::caption(format!("{battery_percentage:.0}%")))
                            .width(Length::Fill)
                            .align_x(cosmic::iced::core::Alignment::End),
                    ]
                    .align_y(cosmic::iced::core::Alignment::Center),
                    canvas::Canvas::<MiniBar, Message, Theme>::new(MiniBar {
                        percentage: (battery_percentage / 100.0) as f32,
                        pulse: if battery.status == "Charging" {
                            self.pulse
                        } else {
                            0.0
                        },
                    })
                    .width(Length::Fill)
                    .height(Length::Fixed(5.0)),
                    text::caption(status),
                ]
                .spacing(spacing.space_xxxs);
                if !details.is_empty() {
                    block = block.push(text::caption(details.join(" \u{b7} ")));
                }
                batteries = batteries.push(block);
            }
            content = content.push(divider::horizontal::default()).push(batteries);
        }

        let mut battery_rows: Vec<Element<Message>> = Vec::new();
        if let Some(energy) = self.energy {
            battery_rows.push(Self::detail_row(
                fl!("energy-remaining"),
                format!("{energy:.1} Wh"),
            ));
        }
        if let Some(full) = self.energy_full {
            battery_rows.push(Self::detail_row(
                fl!("full-capacity"),
                format!("{full:.1} Wh"),
            ));
        }
        if let Some(design) = self.energy_full_design.filter(|design| *design > 0.0) {
            battery_rows.push(Self::detail_row(
                fl!("design-capacity"),
                format!("{design:.1} Wh"),
            ));
        }

        if self.batteries.len() <= 1 {
            let mut health_rows: Vec<Element<Message>> = Vec::new();
            if let Some(health) = self.batteries.first().and_then(|b| b.health_percentage()) {
                health_rows.push(Self::detail_row(
                    fl!("battery-health"),
                    format!("{health:.0}%"),
                ));
            }
            if let Some(temp) = self.temperature {
                health_rows.push(Self::detail_row(
                    fl!("temperature"),
                    Self::format_temperature(temp),
                ));
            }
            if let Some(cycles) = self.cycle_count {
                health_rows.push(Self::detail_row(fl!("cycle-count"), format!("{cycles}")));
            }
            if let Some(limit) = self.charge_limit {
                health_rows.push(Self::detail_row(
                    fl!("charge-limit"),
                    format!("{limit:.0}%"),
                ));
            }
            battery_rows.append(&mut health_rows);
        }
        if !battery_rows.is_empty() {
            content = content
                .push(divider::horizontal::default())
                .push(text::body(fl!("section-battery")).font(cosmic::font::semibold()))
                .push(column::with_children(battery_rows).spacing(spacing.space_xxxs));
        }
        container(content.push(self.panel_footer()))
            .padding(spacing.space_s)
            .into()
    }

    fn format_percentage(&self) -> String {
        if self.no_battery {
            return String::new();
        }
        match self.percentage {
            Some(percentage) => format!("{percentage:.0}%"),
            None => EMPTY_LABEL.to_string(),
        }
    }

    /// The panel label, per the configured display mode.
    fn format_panel_string(&self, watts: Option<f64>) -> String {
        let label = match self.config.panel_display {
            PanelDisplay::Percentage => self.format_percentage(),
            PanelDisplay::Power => self.format_power_string(watts, true),
            PanelDisplay::Both => {
                let percentage = self.format_percentage();
                // No time estimate here, or the panel entry gets very wide.
                let power = self.format_power_string(watts, false);
                match (percentage.is_empty(), power.is_empty()) {
                    (_, true) => percentage,
                    (true, _) => power,
                    _ => format!("{}  {}", percentage, power),
                }
            }
        };

        // A mode with nothing to report would otherwise render an empty button,
        // leaving only a sliver of padding to click to reach the popup. A battery
        // idling at a charge threshold reports 0W indefinitely, so this is not a
        // momentary state.
        if label.is_empty() {
            EMPTY_LABEL.to_string()
        } else {
            label
        }
    }

    /// Charge level only needs a lazy poll, but the popup shows live watts, so
    /// stay fast whenever it is open.
    fn poll_interval_ms(&self) -> u64 {
        if self.no_battery || self.stale || self.poll_tracker.backed_off() {
            NO_BATTERY_POLL_MS
        } else if self.popup.is_some() || self.config.panel_display != PanelDisplay::Percentage {
            FAST_POLL_MS
        } else {
            SLOW_POLL_MS
        }
    }

    fn apply_poll_interval(&self) {
        POLL_MS.store(self.poll_interval_ms(), Ordering::Relaxed);
    }

    fn charging_below_full(&self) -> bool {
        !self.no_battery
            && self.status == "Charging"
            && self.percentage.is_some_and(|percentage| percentage < 100.0)
    }

    /// True whenever a pulsing fill is actually drawn: the popup is open or
    /// the panel icon is visible.
    fn battery_pulse_visible(&self) -> bool {
        self.popup.is_some()
            || (self.core.applet.is_horizontal() && self.config.show_panel_icon)
    }

    /// Point the segmented control at whatever the config currently says.
    fn sync_display_modes(&mut self) {
        let active = self
            .display_modes
            .iter()
            .find(|entity| {
                self.display_modes.data::<PanelDisplay>(*entity) == Some(&self.config.panel_display)
            });
        if let Some(entity) = active {
            self.display_modes.activate(entity);
        }
    }

    fn format_time(seconds: i64) -> String {
        if seconds <= 0 {
            return String::new();
        }
        let hours = seconds / 3600;
        let minutes = (seconds % 3600) / 60;
        if hours > 0 {
            format!("{}{} {}{}", hours, fl!("hours"), minutes, fl!("minutes"))
        } else if minutes > 0 {
            format!("{}{}", minutes, fl!("minutes"))
        } else {
            format!("{}{}", seconds, fl!("seconds"))
        }
    }

    fn format_temperature(temp: f64) -> String {
        format!("{temp:.1}{}", fl!("degrees"))
    }
}

fn poll_task() -> Task<Action<Message>> {
    Task::perform(battery::poll_batteries(), |result| match result {
        Ok(data) => Message::Update(data),
        Err(error) => {
            log::debug!("battery poll failed: {error}");
            Message::PollFailed {
                absent: error == battery::PollError::Absent,
            }
        }
    })
    .map(Action::App)
}

/// Fluent wraps interpolated arguments in bidi isolate marks (`U+2068`/`U+2069`).
/// Text widgets ignore them, but canvas text with basic shaping draws them as
/// tofu boxes, so strip the isolate controls before handing text to the canvas.
fn strip_bidi_isolates(text: &str) -> String {
    text.chars()
        .filter(|character| !matches!(character, '\u{2066}'..='\u{2069}'))
        .collect()
}

/// The kernel reports a fixed set of status strings. Name the ones we know how
/// to name and pass anything else through, so an unexpected status still shows.
fn localize_status(status: &str) -> String {
    match status {
        "Charging" => fl!("status-charging"),
        "Discharging" => fl!("status-discharging"),
        "Full" | "Fully Charged" => fl!("status-full"),
        "Not charging" => fl!("status-not-charging"),
        other => other.to_string(),
    }
}

fn battery_fill_color(theme: &Theme, pct: f32) -> Color {
    if pct > 0.20 {
        theme.cosmic().success_color().into()
    } else if pct > 0.10 {
        theme.cosmic().warning_color().into()
    } else {
        theme.cosmic().destructive_color().into()
    }
}

/// One smooth 0→1→0 breath over [`PULSE_PERIOD`], starting at base brightness.
fn pulse_wave(elapsed: Duration) -> f32 {
    let phase = elapsed.as_secs_f32() * std::f32::consts::TAU / PULSE_PERIOD.as_secs_f32();
    0.5 - 0.5 * phase.cos()
}

/// Blend `color` toward white by up to [`PULSE_STRENGTH`]; `pulse` of 0 returns
/// the base color untouched.
fn pulse_fill(color: Color, pulse: f32) -> Color {
    let t = pulse.clamp(0.0, 1.0) * PULSE_STRENGTH;
    Color::from_rgba(
        color.r + (1.0 - color.r) * t,
        color.g + (1.0 - color.g) * t,
        color.b + (1.0 - color.b) * t,
        color.a,
    )
}

fn battery_track_color(theme: &Theme) -> Color {
    let divider: Color = theme.cosmic().background(theme.transparent).divider.into();
    Color::from_rgba(divider.r, divider.g, divider.b, 0.25)
}

fn battery_outline_color(theme: &Theme) -> Color {
    let divider: Color = theme.cosmic().background(theme.transparent).divider.into();
    Color::from_rgba(divider.r, divider.g, divider.b, 0.65)
}

struct BatteryIcon {
    percentage: f32,
    signal: Color,
    pulse: f32,
}

impl canvas::Program<Message, cosmic::Theme> for BatteryIcon {
    type State = ();

    fn draw(
        &self,
        _state: &(),
        renderer: &cosmic::iced::Renderer,
        _theme: &Theme,
        bounds: cosmic::iced::Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());

        use cosmic::iced::{Point, Size};
        let shell = canvas::Path::new(|b| {
            b.rounded_rectangle(Point::new(1.0, 1.0), Size::new(97.0, 46.0), 9.0.into());
        });
        frame.stroke(
            &shell,
            canvas::Stroke::default()
                .with_width(2.0)
                .with_color(self.signal),
        );
        let terminal = canvas::Path::new(|b| {
            b.rounded_rectangle(Point::new(101.0, 16.0), Size::new(5.0, 16.0), 2.5.into());
        });
        frame.fill(&terminal, self.signal);

        // Fill the final segment fractionally so even a 1% charge is visible.
        let level = self.percentage.clamp(0.0, 1.0) * 18.0;
        let cells = canvas::Path::new(|b| {
            for i in 0..level.ceil() as usize {
                let width = 3.4 * (level - i as f32).min(1.0);
                b.rectangle(
                    Point::new(6.0 + i as f32 * 4.9, 7.0),
                    Size::new(width, 34.0),
                );
            }
        });
        frame.fill(&cells, pulse_fill(self.signal, self.pulse));

        vec![frame.into_geometry()]
    }
}

struct MiniBar {
    percentage: f32,
    pulse: f32,
}

impl canvas::Program<Message, cosmic::Theme> for MiniBar {
    type State = ();

    fn draw(
        &self,
        _state: &(),
        renderer: &cosmic::iced::Renderer,
        theme: &Theme,
        bounds: cosmic::iced::Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let width = bounds.width;
        let height = bounds.height;
        let radius = height / 2.0;
        let percentage = self.percentage.clamp(0.0, 1.0);

        let track = canvas::Path::new(|b| {
            b.rounded_rectangle(
                cosmic::iced::Point::new(0.0, 0.0),
                cosmic::iced::Size::new(width, height),
                cosmic::iced::border::Radius::from(radius),
            )
        });
        frame.fill(&track, battery_track_color(theme));

        let fill_width = width * percentage;
        if fill_width > 0.0 {
            let fill = canvas::Path::new(|b| {
                b.rounded_rectangle(
                    cosmic::iced::Point::new(0.0, 0.0),
                    cosmic::iced::Size::new(fill_width, height),
                    cosmic::iced::border::Radius::from(radius.min(fill_width / 2.0)),
                )
            });
            frame.fill(
                &fill,
                pulse_fill(battery_fill_color(theme, percentage), self.pulse),
            );
        }

        vec![frame.into_geometry()]
    }
}

struct TrendChart {
    points: Vec<Option<TrendPoint>>,
    bucket_span: Duration,
}

impl TrendChart {
    fn point_at_x(&self, x: f32, plot_left: f32, plot_width: f32) -> Option<(usize, TrendPoint)> {
        let last_index = self.points.len().checked_sub(1)? as f32;
        let mut best: Option<(usize, TrendPoint, f32)> = None;
        for (index, point) in self.points.iter().enumerate() {
            let Some(point) = point else { continue };
            let point_x = plot_left + (index as f32 / last_index) * plot_width;
            let distance = (point_x - x).abs();
            if best.is_none_or(|(_, _, closest)| distance < closest) {
                best = Some((index, *point, distance));
            }
        }
        best.map(|(index, point, _)| (index, point))
    }
}

impl canvas::Program<Message, cosmic::Theme> for TrendChart {
    type State = ();

    fn draw(
        &self,
        _state: &(),
        renderer: &cosmic::iced::Renderer,
        theme: &Theme,
        bounds: cosmic::iced::Rectangle,
        cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        use cosmic::iced::Point;

        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let available: Vec<(usize, TrendPoint)> = self
            .points
            .iter()
            .enumerate()
            .filter_map(|(index, point)| point.map(|point| (index, point)))
            .collect();
        if available.len() < 2 {
            return vec![frame.into_geometry()];
        }

        let width = bounds.width;
        let height = bounds.height;
        let pad_x = 5.0;
        let pad_top = 18.0;
        let pad_bottom = 5.0;
        let plot_width = (width - pad_x * 2.0).max(1.0);
        let half_height = ((height - pad_top - pad_bottom) / 2.0).max(1.0);
        let zero_y = pad_top + half_height;
        let max = available
            .iter()
            .map(|(_, point)| point.signed_watts.abs())
            .fold(1.0, f32::max);

        let last_index = (self.points.len() - 1) as f32;
        let x_at = |index: usize| pad_x + (index as f32 / last_index) * plot_width;
        let y_at = |value: f32| zero_y - (value / max) * half_height;

        let charge: Color = theme.cosmic().accent_color().into();
        let discharge: Color = theme.cosmic().success_color().into();
        let divider: Color = theme.cosmic().background(theme.transparent).divider.into();
        let text_color: Color = theme.cosmic().on_bg_color().into();
        let tone = |value: f32| {
            if value > 0.0 {
                charge
            } else if value < 0.0 {
                discharge
            } else {
                divider
            }
        };

        let grid = canvas::Path::new(|b| {
            let mut x = pad_x;
            while x <= width - pad_x {
                let mut y = pad_top;
                while y <= height - pad_bottom {
                    b.circle(Point::new(x, y), 0.75);
                    y += 8.0;
                }
                x += 8.0;
            }
        });
        frame.fill(&grid, Color { a: 0.45, ..divider });

        // The zero baseline is what separates charging above from discharge below.
        let baseline = canvas::Path::new(|b| {
            b.move_to(Point::new(pad_x, zero_y));
            b.line_to(Point::new(width - pad_x, zero_y));
        });
        frame.stroke(
            &baseline,
            canvas::Stroke::default().with_width(1.0).with_color(divider),
        );

        // Only connect adjacent buckets. A missing bucket is a real gap.
        let segments: Vec<(usize, usize, TrendPoint, TrendPoint)> = available
            .windows(2)
            .filter(|pair| pair[1].0 == pair[0].0 + 1)
            .map(|pair| (pair[0].0, pair[1].0, pair[0].1, pair[1].1))
            .collect();
        for positive in [true, false] {
            let hatch = canvas::Path::new(|b| {
                for &(i, j, a, next) in &segments {
                    if (a.signed_watts + next.signed_watts >= 0.0) != positive {
                        continue;
                    }
                    let mut x = x_at(i);
                    while x < x_at(j) {
                        let t = (x - x_at(i)) / (x_at(j) - x_at(i));
                        let value = a.signed_watts + (next.signed_watts - a.signed_watts) * t;
                        b.move_to(Point::new(x, zero_y));
                        b.line_to(Point::new(x, y_at(value)));
                        x += 4.0;
                    }
                }
            });
            frame.stroke(
                &hatch,
                canvas::Stroke::default().with_width(1.0).with_color(Color {
                    a: 0.30,
                    ..if positive { charge } else { discharge }
                }),
            );

            let line = canvas::Path::new(|b| {
                for &(i, j, a, next) in &segments {
                    if (a.signed_watts + next.signed_watts >= 0.0) != positive {
                        continue;
                    }
                    b.move_to(Point::new(x_at(i), y_at(a.signed_watts)));
                    b.line_to(Point::new(x_at(j), y_at(next.signed_watts)));
                }
            });
            frame.stroke(
                &line,
                canvas::Stroke::default().with_width(2.0).with_color(if positive {
                    charge
                } else {
                    discharge
                }),
            );
        }

        // Mark plug/unplug crossings where the trace passes through zero.
        let transitions = canvas::Path::new(|b| {
            for &(_i, _j, a, next) in &segments {
                if (a.signed_watts >= 0.0) == (next.signed_watts >= 0.0)
                    || a.signed_watts == next.signed_watts
                {
                    continue;
                }
                let t = -a.signed_watts / (next.signed_watts - a.signed_watts);
                let i = _i;
                let j = _j;
                let x = x_at(i) + t * (x_at(j) - x_at(i));
                b.move_to(Point::new(x, pad_top));
                b.line_to(Point::new(x, height - pad_bottom));
            }
        });
        frame.stroke(
            &transitions,
            canvas::Stroke::default()
                .with_width(1.0)
                .with_color(Color { a: 0.45, ..divider }),
        );

        if let Some(&(index, point)) = available.last() {
            let tip = canvas::Path::circle(
                Point::new(x_at(index), y_at(point.signed_watts)),
                3.6,
            );
            frame.fill(&tip, tone(point.signed_watts));
        }

        if let Some(cursor) = cursor.position_in(bounds) {
            if cursor.x >= pad_x && cursor.x <= width - pad_x {
                if let Some((index, point)) =
                    self.point_at_x(cursor.x, pad_x, plot_width)
                {
                    let x = x_at(index);
                    let y = y_at(point.signed_watts);
                    let crosshair = canvas::Path::new(|b| {
                        b.move_to(Point::new(x, pad_top));
                        b.line_to(Point::new(x, height - pad_bottom));
                    });
                    frame.stroke(
                        &crosshair,
                        canvas::Stroke::default()
                            .with_width(1.0)
                            .with_color(Color { a: 0.75, ..divider }),
                    );
                    let dot = canvas::Path::circle(Point::new(x, y), 3.8);
                    frame.fill(&dot, tone(point.signed_watts));
                    frame.stroke(
                        &dot,
                        canvas::Stroke::default()
                            .with_width(1.2)
                            .with_color(Color::WHITE),
                    );

                    let age = Instant::now().saturating_duration_since(point.at);
                    let when = if age <= self.bucket_span.max(Duration::from_secs(1)) {
                        fl!("trend-now")
                    } else {
                        fl!(
                            "trend-ago",
                            time = PowerMonitor::format_time(age.as_secs() as i64)
                        )
                    };
                    let sign = if point.signed_watts > 0.0 {
                        "+"
                    } else if point.signed_watts < 0.0 {
                        "-"
                    } else {
                        ""
                    };
                    let reading = format!(
                        "{}{}",
                        sign,
                        PowerMonitor::format_watts_labeled(f64::from(point.signed_watts.abs()))
                    );
                    let label = strip_bidi_isolates(&format!("{when}   {reading}"));
                    let right_aligned = x > width * 0.58;
                    frame.fill_text(canvas::Text {
                        content: label,
                        position: Point::new(
                            if right_aligned { x - 7.0 } else { x + 7.0 },
                            1.0,
                        ),
                        max_width: width,
                        color: text_color,
                        size: cosmic::iced::Pixels(11.0),
                        line_height: cosmic::iced::core::text::LineHeight::default(),
                        font: cosmic::iced::Font::DEFAULT,
                        align_x: if right_aligned {
                            cosmic::iced::alignment::Horizontal::Right.into()
                        } else {
                            cosmic::iced::alignment::Horizontal::Left.into()
                        },
                        align_y: cosmic::iced::alignment::Vertical::Top,
                        shaping: cosmic::iced::core::text::Shaping::Basic,
                    });
                }
            }
        }
        vec![frame.into_geometry()]
    }
}

struct PanelBatteryIcon {
    percentage: f32,
    charging: bool,
    pulse: f32,
}

impl canvas::Program<Message, cosmic::Theme> for PanelBatteryIcon {
    type State = ();

    fn draw(
        &self,
        _state: &(),
        renderer: &cosmic::iced::Renderer,
        theme: &Theme,
        bounds: cosmic::iced::Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let width = bounds.width;
        let height = bounds.height;
        let percentage = self.percentage.clamp(0.0, 1.0);
        let fill_color = battery_fill_color(theme, percentage);
        let outline = battery_outline_color(theme);

        let body = cosmic::iced::Rectangle::new(
            cosmic::iced::Point::new(0.5, 0.5),
            cosmic::iced::Size::new(width - 5.0, height - 1.0),
        );
        let body_path = canvas::Path::new(|b| {
            b.rounded_rectangle(
                body.position(),
                body.size(),
                cosmic::iced::border::Radius::from(2.0),
            )
        });

        let fill_width = (body.width - 3.0) * percentage;
        if fill_width > 0.0 {
            let fill = canvas::Path::new(|b| {
                b.rounded_rectangle(
                    cosmic::iced::Point::new(2.0, 2.0),
                    cosmic::iced::Size::new(fill_width, body.height - 3.0),
                    cosmic::iced::border::Radius::from(1.0_f32.min(fill_width / 2.0)),
                )
            });
            frame.fill(&fill, pulse_fill(fill_color, self.pulse));
        }
        frame.stroke(
            &body_path,
            canvas::Stroke::default().with_width(1.0).with_color(outline),
        );

        let nub = canvas::Path::new(|b| {
            b.rounded_rectangle(
                cosmic::iced::Point::new(width - 4.0, height / 2.0 - 2.0),
                cosmic::iced::Size::new(2.5, 4.0),
                cosmic::iced::border::Radius::from(1.0),
            )
        });
        frame.fill(&nub, outline);

        if self.charging {
            let bolt = canvas::Path::new(|b| {
                b.move_to(cosmic::iced::Point::new(10.0, 3.0));
                b.line_to(cosmic::iced::Point::new(7.5, 8.0));
                b.line_to(cosmic::iced::Point::new(10.0, 8.0));
                b.line_to(cosmic::iced::Point::new(9.5, 11.5));
                b.line_to(cosmic::iced::Point::new(12.5, 7.0));
                b.line_to(cosmic::iced::Point::new(10.0, 7.0));
                b.close();
            });
            frame.stroke(
                &bolt,
                canvas::Stroke::default()
                    .with_width(2.4)
                    .with_color(BOLT_EDGE_COLOR)
                    .with_line_join(canvas::LineJoin::Round),
            );
            frame.fill(&bolt, BOLT_CORE_COLOR);
            frame.stroke(
                &bolt,
                canvas::Stroke::default()
                    .with_width(0.8)
                    .with_color(BOLT_CORE_COLOR)
                    .with_line_join(canvas::LineJoin::Round),
            );
        }

        vec![frame.into_geometry()]
    }
}

impl cosmic::Application for PowerMonitor {
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    type Message = Message;
    const APP_ID: &'static str = ID;

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, _flags: Self::Flags) -> (Self, Task<Action<Self::Message>>) {
        log::info!("Starting Power Monitor");

        let config_handler = Config::new(ID, PowerMonitorConfig::VERSION)
            .inspect_err(|e| log::warn!("failed to open config, using defaults: {e}"))
            .ok();
        let config = config_handler
            .as_ref()
            .map(|handler| {
                PowerMonitorConfig::get_entry(handler).unwrap_or_else(|(errs, config)| {
                    for err in errs {
                        log::warn!("config load error: {err}");
                    }
                    config
                })
            })
            .unwrap_or_default();

        let mut display_modes = segmented_button::SingleSelectModel::default();
        for mode in PanelDisplay::ALL {
            display_modes.insert().text(mode.label()).data(mode);
        }

        let mut app = PowerMonitor {
            core,
            config,
            config_handler,
            display_modes,
            ..Default::default()
        };
        app.sync_display_modes();
        app.apply_poll_interval();

        (app, poll_task())
    }

    fn on_close_requested(&self, id: cosmic::iced::window::Id) -> Option<Message> {
        Some(Message::PopupClosed(id))
    }

    fn update(&mut self, message: Self::Message) -> Task<Action<Self::Message>> {
        match message {
            Message::TogglePopup => {
                return if let Some(popup_id) = self.popup.take() {
                    self.apply_poll_interval();
                    destroy_popup(popup_id)
                } else {
                    let Some(main_id) = self.core.main_window_id() else {
                        return Task::none();
                    };
                    let new_id = Id::unique();
                    self.popup.replace(new_id);

                    let mut popup_settings = self.core.applet.get_popup_settings(
                        main_id,
                        new_id,
                        None,
                        None,
                        None,
                    );

                    popup_settings.positioner.size_limits = Limits::NONE
                        .max_width(372.0)
                        .min_width(300.0)
                        .min_height(200.0)
                        .max_height(1080.0);

                    self.apply_poll_interval();
                    // The subscription delivers the next fresh sample. Avoid a
                    // second immediate poll racing it on popup open.
                    get_popup(popup_settings)
                };
            }
            Message::PopupClosed(popup_id) => {
                if self.popup.as_ref() == Some(&popup_id) {
                    self.popup = None;
                    self.apply_poll_interval();
                }
            }
            Message::Update(data) => {
                log::debug!(
                    "battery update: {:?}% {} {:?}W",
                    data.percentage,
                    data.status,
                    data.energy_rate
                );
                let now = Instant::now();
                self.poll_tracker.succeed();
                self.stale = false;
                self.watts = data.energy_rate;
                if let Some(watts) = data.energy_rate {
                    self.display_watts.go_mut(watts as f32, now);
                }
                self.percentage = data.percentage;
                self.status = data.status;
                let (time_to_empty, time_to_full) = self.eta.update(
                    now,
                    &self.status,
                    data.energy_rate,
                    data.energy,
                    data.energy_full,
                );
                self.time_to_empty = time_to_empty;
                self.time_to_full = time_to_full;
                self.energy = data.energy;
                self.energy_full = data.energy_full;
                self.energy_full_design = data.energy_full_design;
                self.cycle_count = data.cycle_count;
                self.temperature = data.temperature;
                self.charge_limit = data.charge_limit;
                self.no_battery = false;
                if let Some(rate) = data.energy_rate {
                    let signed = match self.status.as_str() {
                        "Charging" if rate > 0.0 => rate,
                        "Discharging" if rate > 0.0 => -rate,
                        _ => 0.0,
                    };
                    self.history.push(now, signed);
                }
                self.batteries = data.batteries;
                if self.charging_below_full() {
                    if self.pulse_started.is_none() {
                        self.pulse_started = Some(now);
                    }
                } else {
                    self.pulse = 0.0;
                    self.pulse_started = None;
                }
                self.apply_poll_interval();
            }
            Message::PollFailed { absent } => match self.poll_tracker.fail(absent) {
                PollFailure::Keep => {}
                PollFailure::Stale => {
                    if !self.stale {
                        log::warn!("battery readings unavailable; keeping last sample");
                    }
                    self.stale = true;
                    self.pulse = 0.0;
                    self.pulse_started = None;
                    self.apply_poll_interval();
                }
                PollFailure::Absent => {
                    if !self.no_battery {
                        log::warn!("No battery detected");
                    }
                    self.no_battery = true;
                    self.stale = false;
                    self.watts = None;
                    self.percentage = None;
                    self.status = String::new();
                    self.time_to_empty = 0;
                    self.time_to_full = 0;
                    self.energy = None;
                    self.energy_full = None;
                    self.energy_full_design = None;
                    self.cycle_count = None;
                    self.temperature = None;
                    self.charge_limit = None;
                    self.pulse = 0.0;
                    self.pulse_started = None;
                    self.history.clear();
                    self.batteries = Vec::new();
                    self.apply_poll_interval();
                }
            },
            Message::DisplayModeSelected(entity) => {
                let Some(mode) = self.display_modes.data::<PanelDisplay>(entity).copied() else {
                    return Task::none();
                };
                self.display_modes.activate(entity);

                if let Some(handler) = &self.config_handler {
                    if let Err(e) = self.config.set_panel_display(handler, mode) {
                        log::warn!("failed to persist panel_display: {e}");
                    }
                } else {
                    self.config.panel_display = mode;
                }

                self.apply_poll_interval();
            }
            Message::PanelIconToggled(enabled) => {
                if let Some(handler) = &self.config_handler {
                    if let Err(e) = self.config.set_show_panel_icon(handler, enabled) {
                        log::warn!("failed to persist show_panel_icon: {e}");
                    }
                } else {
                    self.config.show_panel_icon = enabled;
                }
            }
            Message::PulseTick => {
                if self.charging_below_full() {
                    let now = Instant::now();
                    let started = *self.pulse_started.get_or_insert(now);
                    self.pulse = pulse_wave(now.saturating_duration_since(started));
                } else {
                    self.pulse = 0.0;
                    self.pulse_started = None;
                }
            }
            Message::ConfigUpdated(config) => {
                self.config = config;
                self.sync_display_modes();
                self.apply_poll_interval();
            }
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Self::Message> {
        let animated = self.watts.map(|_| {
            self.display_watts.interpolate_with(|v| v, Instant::now()) as f64
        });
        let label = text::body(self.format_panel_string(animated));

        let content: Element<Message> = if self.core.applet.is_horizontal()
            && !self.no_battery
            && self.config.show_panel_icon
        {
            let glyph = canvas::Canvas::<PanelBatteryIcon, Message, Theme>::new(PanelBatteryIcon {
                percentage: self.percentage.map_or(0.0, |value| (value / 100.0) as f32),
                charging: self.status == "Charging",
                pulse: self.pulse,
            })
            .width(Length::Fixed(22.0))
            .height(Length::Fixed(14.0));

            row![glyph, label]
                .spacing(6)
                .align_y(cosmic::iced::core::Alignment::Center)
                .into()
        } else {
            label.into()
        };

        // AppletIcon draws no background at rest, just a hover highlight, and takes
        // its text colour from the panel, so the applet sits among the other panel
        // icons instead of on a grey pill. Sizing comes from the panel, like the
        // desktop's own text applets, so the highlight fills the panel row.
        let (_, height) = self.core.applet.suggested_size(true);
        let (major, minor) = self.core.applet.suggested_padding(true);
        let (horizontal, vertical) = if self.core.applet.is_horizontal() {
            (major, minor)
        } else {
            (minor, major)
        };
        let content_height = f32::from(height + 2 * vertical);

        let btn = button::custom(container(content).center_y(Length::Fixed(content_height)))
            .class(cosmic::theme::Button::AppletIcon)
            .on_press_down(Message::TogglePopup)
            .padding([0, horizontal]);

        self.core.applet.autosize_window(btn).into()
    }

    fn view_window(&self, _id: Id) -> Element<'_, Self::Message> {
        self.core
            .applet
            .popup_container(self.popup_body(&cosmic::theme::active()))
            .into()
    }

    fn subscription(&self) -> Subscription<Message> {
        let battery = Subscription::run_with(std::any::TypeId::of::<()>(), |_state| {
            futures_util::stream::unfold((), |_| async move {
                // Startup already polls immediately. Wait before reading so
                // the scheduled update doesn't hold a stale sample.
                tokio::time::sleep(Duration::from_millis(POLL_MS.load(Ordering::Relaxed))).await;
                match battery::poll_batteries().await {
                    Ok(data) => Some((Message::Update(data), ())),
                    Err(error) => {
                        log::debug!("battery poll failed: {error}");
                        Some((
                            Message::PollFailed {
                                absent: error == battery::PollError::Absent,
                            },
                            (),
                        ))
                    }
                }
            })
        });

        // Picks up edits made to the config file directly, and keeps multiple
        // instances of the applet in agreement.
        let config = self
            .core
            .watch_config::<PowerMonitorConfig>(ID)
            .map(|update| {
                for err in update.errors {
                    log::warn!("config watch error: {err}");
                }
                Message::ConfigUpdated(update.config)
            });

        // Runs only while charging, below full, and with a pulsing fill on
        // screen; unplugging or filling stops the ticks entirely.
        let pulse = if self.charging_below_full() && self.battery_pulse_visible() {
            cosmic::iced::time::every(Duration::from_millis(PULSE_TICK_MS))
                .map(|_| Message::PulseTick)
        } else {
            Subscription::none()
        };

        Subscription::batch(vec![battery, config, pulse])
    }
}

#[cfg(test)]
mod tests {
    use super::{
        pulse_fill, pulse_wave, strip_bidi_isolates, EtaSmoother, PollFailure, PollTracker,
        PowerHistory, PowerMonitor, HISTORY_WINDOW, POLL_FAILURE_GRACE, PULSE_PERIOD,
        PULSE_STRENGTH, TREND_BUCKETS,
    };
    use cosmic::iced::Color;
    use std::time::{Duration, Instant};

    /// Builds the health inputs directly so the ratio can be checked against
    /// the values real hardware reports.
    fn health_for(energy_full: f64, design: Option<f64>) -> Option<f64> {
        let design = design?;
        if design <= 0.0 || energy_full <= 0.0 {
            return None;
        }
        Some(energy_full / design * 100.0)
    }

    #[test]
    fn health_is_one_hundred_when_full_matches_design() {
        // BAT0 on this machine: energy_full == energy_full_design == 49.815 Wh
        assert_eq!(health_for(49.815, Some(49.815)), Some(100.0));
    }

    #[test]
    fn health_scales_down_with_capacity_loss() {
        let h = health_for(39.83, Some(49.815)).unwrap();
        assert!((h - 79.955).abs() < 0.01, "got {h}");
    }

    #[test]
    fn health_is_none_without_design_capacity() {
        assert_eq!(health_for(49.815, None), None);
    }

    #[test]
    fn health_is_none_on_zero_design_capacity() {
        assert_eq!(health_for(49.815, Some(0.0)), None);
        assert_eq!(health_for(49.815, Some(-1.0)), None);
    }

    #[test]
    fn health_is_none_on_zero_full_capacity() {
        assert_eq!(health_for(0.0, Some(49.815)), None);
    }

    #[test]
    fn temperature_keeps_tenths() {
        let formatted = PowerMonitor::format_temperature(30.5);
        assert!(formatted.starts_with("30.5"), "got {formatted}");
        assert!(formatted.ends_with("°C"), "got {formatted}");
    }

    #[test]
    fn history_discards_samples_older_than_window() {
        let now = Instant::now();
        let mut history = PowerHistory::default();
        history.push(now - HISTORY_WINDOW - Duration::from_secs(1), 5.0);
        history.push(now, 7.0);

        let snapshot = history.snapshot();
        assert_eq!(snapshot.span, Duration::ZERO);
        assert!(snapshot.points.is_empty());
    }

    #[test]
    fn history_waits_for_minimum_span() {
        let now = Instant::now();
        let mut history = PowerHistory::default();
        history.push(now - Duration::from_secs(10), 5.0);
        history.push(now, 7.0);

        assert!(history.snapshot().points.is_empty());
    }

    #[test]
    fn history_resamples_real_samples_and_keeps_empty_buckets_empty() {
        let now = Instant::now();
        let mut history = PowerHistory::default();
        history.push(now - Duration::from_secs(120), -10.0);
        history.push(now - Duration::from_secs(60), -20.0);
        history.push(now, 30.0);

        let snapshot = history.snapshot();
        let points = &snapshot.points;
        assert_eq!(points.len(), TREND_BUCKETS);
        assert_eq!(points.iter().flatten().count(), 3);
        assert!(points.iter().any(Option::is_none));
        assert_eq!(points[0].map(|point| point.signed_watts), Some(-10.0));
        assert_eq!(points[24].map(|point| point.signed_watts), Some(-20.0));
        assert_eq!(points[47].map(|point| point.signed_watts), Some(30.0));
        assert_eq!(snapshot.span, Duration::from_secs(120));
    }

    #[test]
    fn history_stats_use_time_weight_and_raw_peak() {
        let now = Instant::now();
        let mut history = PowerHistory::default();
        history.push(now - Duration::from_secs(300), 10.0);
        history.push(now - Duration::from_secs(290), 40.0);
        history.push(now - Duration::from_secs(200), 20.0);
        history.push(now - Duration::from_secs(100), 5.0);

        let snapshot = history.snapshot();
        let (avg, peak) = snapshot.stats.unwrap();
        // Only the 10 s interval between the first two samples is short enough
        // to count as observed; the 90 s and 100 s gaps are skipped.
        assert!((avg - 10.0).abs() < 0.0001, "got {avg}");
        assert_eq!(peak, 40.0);
    }

    #[test]
    fn history_weights_dense_samples_by_time_not_count() {
        let now = Instant::now();
        let mut history = PowerHistory::default();
        // 60 s at 10 W sampled every 5 s, then 60 s at 30 W sampled every
        // 0.25 s. Sample mean would be ~29 W; time-weighted mean is 20 W.
        for step in 0..=12 {
            history.push(
                now - Duration::from_secs(120) + Duration::from_secs(step * 5),
                10.0,
            );
        }
        let dense_start = now - Duration::from_secs(60);
        for step in 1..=240 {
            history.push(dense_start + Duration::from_millis(step * 250), 30.0);
        }
        let (avg, peak) = history.snapshot().stats.unwrap();
        assert!((avg - 20.0).abs() < 0.5, "got {avg}");
        assert_eq!(peak, 30.0);
    }

    #[test]
    fn pulse_fill_is_identity_at_zero_or_below() {
        let base = Color::from_rgba(0.573, 0.812, 0.612, 1.0);
        assert_eq!(pulse_fill(base, 0.0), base);
        assert_eq!(pulse_fill(base, -1.0), base);
    }

    #[test]
    fn pulse_fill_brightens_toward_white_and_clamps() {
        let base = Color::from_rgba(0.2, 0.4, 0.6, 0.8);
        let half = pulse_fill(base, 0.5);
        let full = pulse_fill(base, 1.0);
        let over = pulse_fill(base, 5.0);

        for (b, h, f) in [
            (base.r, half.r, full.r),
            (base.g, half.g, full.g),
            (base.b, half.b, full.b),
        ] {
            assert!(b < h && h < f, "expected {b} < {h} < {f}");
        }
        assert_eq!(full, over);
        assert_eq!(full.a, base.a);
        assert!((full.r - (base.r + (1.0 - base.r) * PULSE_STRENGTH)).abs() < 1e-6);
        assert_eq!(pulse_fill(Color::WHITE, 1.0), Color::WHITE);
    }

    #[test]
    fn pulse_wave_starts_at_base_and_peaks_mid_cycle() {
        assert!(pulse_wave(Duration::ZERO).abs() < 1e-6);
        let peak = pulse_wave(PULSE_PERIOD / 2);
        assert!((peak - 1.0).abs() < 1e-5, "got {peak}");
        let end = pulse_wave(PULSE_PERIOD);
        assert!(end.abs() < 1e-4, "got {end}");

        for frac in [0.1_f32, 0.25, 0.4, 0.6, 0.75, 0.9] {
            let value = pulse_wave(PULSE_PERIOD.mul_f32(frac));
            assert!((0.0..=1.0).contains(&value), "pulse {value} out of range");
        }
    }

    #[test]
    fn poll_tracker_keeps_last_reading_within_grace() {
        let mut tracker = PollTracker::default();
        for _ in 1..POLL_FAILURE_GRACE {
            assert_eq!(tracker.fail(false), PollFailure::Keep);
        }
        assert_eq!(tracker.fail(false), PollFailure::Stale);
        assert!(tracker.backed_off());

        tracker.succeed();
        assert!(!tracker.backed_off());
        assert_eq!(tracker.fail(false), PollFailure::Keep);
    }

    #[test]
    fn poll_tracker_reports_absent_only_after_grace() {
        let mut tracker = PollTracker::default();
        for _ in 1..POLL_FAILURE_GRACE {
            assert_eq!(tracker.fail(true), PollFailure::Keep);
        }
        assert_eq!(tracker.fail(true), PollFailure::Absent);
        assert!(tracker.backed_off());
    }

    #[test]
    fn eta_smoother_calms_estimates_and_resets_on_direction_change() {
        let t0 = Instant::now();
        let mut eta = EtaSmoother::default();

        let (empty, full) = eta.update(t0, "Charging", Some(10.0), Some(5.0), Some(10.0));
        assert_eq!(empty, 0);
        assert_eq!(full, 1800);

        // One 4 s time constant after a jump to 30 W, the smoothed rate is
        // ~22.6 W instead of 30 W, so the estimate stays closer to 13 min
        // than the immediate 10 min.
        let t1 = t0 + Duration::from_secs(4);
        let (_, full_after) = eta.update(t1, "Charging", Some(30.0), Some(5.0), Some(10.0));
        assert!(
            (700..=850).contains(&full_after),
            "smoothed estimate was {full_after}"
        );

        // Changing direction drops the old average instead of blending.
        let t2 = t1 + Duration::from_secs(1);
        let (empty_after, full_after) =
            eta.update(t2, "Discharging", Some(20.0), Some(5.0), Some(10.0));
        assert_eq!(empty_after, 900);
        assert_eq!(full_after, 0);

        // Missing power or an inactive status produces no invented estimate.
        assert_eq!(
            eta.update(t2 + Duration::from_secs(1), "Discharging", None, Some(5.0), Some(10.0)),
            (0, 0)
        );
        assert_eq!(
            eta.update(t2 + Duration::from_secs(2), "Full", Some(5.0), Some(5.0), Some(10.0)),
            (0, 0)
        );
    }

    #[test]
    fn canvas_tooltip_strips_fluent_bidi_isolates() {
        assert_eq!(
            strip_bidi_isolates("\u{2068}4m\u{2069} ago   -9.2 W"),
            "4m ago   -9.2 W"
        );
        assert_eq!(strip_bidi_isolates("now   +36.6 W"), "now   +36.6 W");
    }

    #[test]
    fn history_peak_uses_magnitude_across_directions() {
        let now = Instant::now();
        let mut history = PowerHistory::default();
        history.push(now - Duration::from_secs(20), -30.0);
        history.push(now - Duration::from_secs(15), 30.0);
        history.push(now - Duration::from_secs(10), 10.0);
        history.push(now - Duration::from_secs(5), -10.0);
        history.push(now, 10.0);

        let (avg, peak) = history.snapshot().stats.unwrap();
        assert_eq!(peak, 30.0);
        // Four 5 s intervals at magnitudes 30, 30, 10, 10 W average 20 W.
        assert!((avg - 20.0).abs() < 0.001, "got {avg}");
    }
}
