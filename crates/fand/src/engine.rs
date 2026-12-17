//! Startup wiring + the control loop. Per channel each tick:
//!
//! ```text
//! sensor temps → CurveTree::eval (smoothing + graph/mix/flat) → Ramp::step → pwm write
//! ```
//!
//! Any tick error (sensor read failure, implausible reading, failed write)
//! drives every controlled fan to full and exits nonzero — never loop on
//! stale data.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use fand_core::config::SensorConfig;
use fand_core::{
    apply_offset, window_ticks, Config, CurveTree, Ramp, RampConfig, Spinup, SpinupOutcome,
};
use fand_proto::{
    ChannelStatus, Command, ConfigVersion, Persistence, Response, ResponseData, SetConfigResult,
    Status,
};

use crate::failsafe::SharedPaths;
use crate::hub::{EngineCommand, StatusHub};
use crate::hwmon::HwmonDevice;
use crate::nvml::Gpu;

/// On failure every controlled fan is driven to full before exiting.
const FAILSAFE_PWM: u8 = 255;
/// Readings at or outside these bounds mean a broken sensor, not a real
/// temperature (k10temp/NVML report well inside this window).
const TEMP_PLAUSIBLE_MIN_C: f64 = 0.0;
const TEMP_PLAUSIBLE_MAX_C: f64 = 115.0;
/// pwmN_enable value for manual control.
const MANUAL: u8 = 1;
/// pwmN_enable value for firmware auto (same value failsafe::FIRMWARE_AUTO
/// writes as text); used when a reload drops a channel from the config.
const FIRMWARE_AUTO: u8 = 5;

enum SensorSource {
    Hwmon { hwmon_name: String, input: String },
    Nvml { device_index: u32 },
}

struct Channel {
    name: String,
    hwmon_name: String,
    pwm_index: u32,
    /// The channel's bound curve, resolved into an owned tree (smoothing
    /// state lives inside the graph nodes).
    tree: CurveTree,
    spinup: Spinup,
    last_written: Option<u8>,
    /// Copied from config for override validation: the lowest PWM a client
    /// may pin this channel to.
    min_pwm: u8,
    /// Signed bias added to the curve output before the ramp (§8b).
    offset_pwm: i16,
    /// The fan would not start. The header is back on firmware auto and
    /// this channel writes nothing until a reload rebuilds it.
    faulted: bool,
}

/// A client-requested pin: the channel follows `pwm` (through the ramp)
/// instead of its curves until the deadline passes. Runtime-only state —
/// never persisted, dropped on daemon restart.
struct Override {
    pwm: u8,
    expires_at: Instant,
}

/// A channel stuck in manual mode after a failed hand-back to firmware
/// auto (dropped by a reload, or rolled back out of an aborted one).
/// Tracked by raw paths because its HwmonDevice may no longer be part of
/// the engine.
#[derive(Debug, Clone, PartialEq)]
struct UnrestoredChannel {
    name: String,
    pwm_path: PathBuf,
    enable_path: PathBuf,
}

/// A hand-back to firmware auto failed: the channel is stuck in manual
/// mode with nobody driving it. Park it at full blast immediately (fail
/// high — its last curve duty could be idle-quiet) and return the entry
/// that keeps it on the exit restore list.
fn park_unrestored(name: &str, dev: &HwmonDevice, pwm_index: u32) -> UnrestoredChannel {
    match dev.write_pwm(pwm_index, FAILSAFE_PWM) {
        Ok(()) => eprintln!(
            "fand: {name}: stuck in manual mode — parked at pwm {FAILSAFE_PWM} until restored"
        ),
        Err(e) => eprintln!("fand: FAILED to park unrestored {name} at pwm {FAILSAFE_PWM}: {e:#}"),
    }
    UnrestoredChannel {
        name: name.to_string(),
        pwm_path: dev.pwm_path(pwm_index),
        enable_path: dev.pwm_enable_path(pwm_index),
    }
}

/// Longest allowed override TTL; a forgotten override must always hand
/// control back to the curves eventually.
const MAX_OVERRIDE_TTL_S: u64 = 3600;

/// How long a stopped fan gets to answer `start_pwm` before the full-blast
/// rescue, and again before the channel faults. Wall clock, not ticks:
/// `tick_seconds` is configurable and has nothing to do with how long a fan
/// takes to spin up.
const SPINUP_PATIENCE: Duration = Duration::from_secs(10);

pub struct Engine {
    devices: BTreeMap<String, HwmonDevice>,
    gpu: Option<Gpu>,
    sensors: BTreeMap<String, SensorSource>,
    channels: Vec<Channel>,
    overrides: BTreeMap<String, Override>,
    tick: Duration,
    dry_run: bool,
    /// The applied config as TOML text — kept verbatim (comments included)
    /// so `get_config` returns exactly what the user wrote.
    config_toml: String,
    /// Where hwmon devices get re-resolved on reload (fake sysfs in tests).
    hwmon_root: PathBuf,
    /// Restore-on-exit list shared with the failsafe guard and panic hook;
    /// None in dry-run. Reload updates it when the channel set changes.
    failsafe_paths: Option<SharedPaths>,
    /// Channels we switched to manual but failed to hand back to firmware
    /// auto. Their enable paths stay on the guard's restore list until
    /// process exit — a channel we switched to manual must never fall off
    /// that list — and `failsafe()` drives their pwm to full alongside the
    /// live channels.
    unrestored: Vec<UnrestoredChannel>,
    /// The file `ReloadConfig` re-reads; None when the engine was built
    /// from a string only (tests).
    config_path: Option<PathBuf>,
    /// Bumped on every successful config apply and restated in every
    /// status frame, so clients can tell when their config copy is stale.
    config_generation: u64,
    /// Random per-process token stamped on every status frame and config
    /// response. Generations are only ordered within one instance; the
    /// token lets clients refuse to compare them across a daemon restart.
    /// Survives reload (same process), changes on restart (new process).
    instance: u64,
}

impl Engine {
    /// Resolve hardware and build per-channel state from a **validated**
    /// config (`toml_text` is the raw text `cfg` was parsed from). Fails
    /// loudly on: missing hwmon chip, NVML init failure, or a configured
    /// channel whose fan shows no tach under firmware control.
    pub fn from_config(
        cfg: &Config,
        toml_text: &str,
        hwmon_root: &Path,
        dry_run: bool,
    ) -> Result<Self> {
        Self::build(cfg, toml_text, hwmon_root, dry_run, &BTreeSet::new())
    }

    /// `from_config` plus a probe exemption: channels in
    /// `already_controlled` skip the 0-RPM liveness check, because during a
    /// reload *we* hold them — "0 RPM under firmware control means a dead
    /// header" only applies to channels firmware still controls.
    fn build(
        cfg: &Config,
        toml_text: &str,
        hwmon_root: &Path,
        dry_run: bool,
        already_controlled: &BTreeSet<String>,
    ) -> Result<Self> {
        let tick_seconds = cfg.daemon.tick_seconds;

        // Resolve every channel's curve tree first (pure — no hardware
        // touched): the trees decide which sensors the daemon reads at all.
        // A configured-but-unreferenced sensor must neither block startup
        // nor be able to trip the failsafe.
        let mut trees: BTreeMap<String, CurveTree> = BTreeMap::new();
        for (name, ch) in &cfg.channels {
            let window = window_ticks(ch.smoothing_seconds, tick_seconds);
            let tree = CurveTree::build(&cfg.curves, &ch.curve, window)
                .with_context(|| format!("channel `{name}`: resolving curve `{}`", ch.curve))?;
            trees.insert(name.clone(), tree);
        }
        let referenced: BTreeSet<String> = trees
            .values()
            .flat_map(|t| t.sensors().into_iter().map(str::to_string))
            .collect();

        let mut devices = BTreeMap::new();
        let referenced_chips = cfg
            .sensors
            .iter()
            .filter(|(name, _)| referenced.contains(name.as_str()))
            .filter_map(|(_, s)| match s {
                SensorConfig::Hwmon(h) => Some(&h.hwmon_name),
                SensorConfig::Nvml(_) => None,
            })
            .chain(cfg.channels.values().map(|ch| &ch.hwmon_name));
        for name in referenced_chips {
            if !devices.contains_key(name) {
                devices.insert(name.clone(), HwmonDevice::find_by_name(hwmon_root, name)?);
            }
        }

        let needs_nvml = cfg.sensors.iter().any(|(name, s)| {
            referenced.contains(name.as_str()) && matches!(s, SensorConfig::Nvml(_))
        });
        let gpu = if needs_nvml { Some(Gpu::init()?) } else { None };

        let sensors = cfg
            .sensors
            .iter()
            .filter(|(name, _)| referenced.contains(name.as_str()))
            .map(|(name, s)| {
                let source = match s {
                    SensorConfig::Hwmon(h) => SensorSource::Hwmon {
                        hwmon_name: h.hwmon_name.clone(),
                        input: h.input.clone(),
                    },
                    SensorConfig::Nvml(n) => SensorSource::Nvml {
                        device_index: n.device_index,
                    },
                };
                (name.clone(), source)
            })
            .collect();
        let mut channels = Vec::new();
        for (name, ch) in &cfg.channels {
            let pwm_index: u32 = name
                .strip_prefix("pwm")
                .and_then(|s| s.parse().ok())
                .with_context(|| format!("channel `{name}`: name must be pwmN"))?;
            let dev = &devices[&ch.hwmon_name];

            // Liveness probe (before anything is written anywhere): a dead
            // header reads 0 RPM under firmware control.
            let rpm = dev
                .read_fan_rpm(pwm_index)
                .with_context(|| format!("channel `{name}`: liveness probe"))?;
            if rpm == 0 && !already_controlled.contains(name) {
                bail!(
                    "channel `{name}`: fan{pwm_index}_input reads 0 RPM under firmware \
                     control — dead header, refusing to control it"
                );
            }

            let tree = trees
                .remove(name)
                .expect("tree was built for every channel above");

            // Start the ramp from whatever duty firmware left the fan at,
            // so taking over does not step the speed.
            let initial = dev
                .read_pwm(pwm_index)
                .with_context(|| format!("channel `{name}`: reading initial pwm"))?;
            let spinup = Spinup::new(
                Ramp::new(
                    RampConfig {
                        min_pwm: ch.min_pwm,
                        max_step_up: ch.max_step_up,
                        max_step_down: ch.max_step_down,
                        deadband: ch.deadband,
                    },
                    initial,
                ),
                ch.start_pwm,
                SPINUP_PATIENCE,
            );

            eprintln!(
                "fand: channel {name} on {}: fan{pwm_index} at {rpm} RPM, pwm {initial}",
                ch.hwmon_name
            );
            channels.push(Channel {
                name: name.clone(),
                hwmon_name: ch.hwmon_name.clone(),
                pwm_index,
                tree,
                spinup,
                last_written: None,
                min_pwm: ch.min_pwm,
                offset_pwm: ch.offset_pwm,
                faulted: false,
            });
        }

        if channels.is_empty() {
            bail!("config has no channels — nothing to control");
        }

        Ok(Self {
            devices,
            gpu,
            sensors,
            channels,
            overrides: BTreeMap::new(),
            tick: Duration::from_secs(tick_seconds),
            dry_run,
            config_toml: toml_text.to_string(),
            hwmon_root: hwmon_root.to_path_buf(),
            failsafe_paths: None,
            unrestored: Vec::new(),
            config_path: None,
            config_generation: 0,
            instance: random_instance()?,
        })
    }

    /// Hand the engine the restore-on-exit list it shares with the
    /// failsafe guard, so reloads can keep it in sync with the channel set.
    pub fn set_failsafe_paths(&mut self, paths: SharedPaths) {
        self.failsafe_paths = Some(paths);
    }

    /// The file `ReloadConfig` and SIGHUP re-read.
    pub fn set_config_source(&mut self, path: PathBuf) {
        self.config_path = Some(path);
    }

    /// pwmN_enable paths for every controlled channel — what the failsafe
    /// guard and panic hook must restore. Includes channels a reload
    /// dropped but failed to hand back: those are still in manual mode.
    pub fn enable_paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self
            .channels
            .iter()
            .map(|ch| self.devices[&ch.hwmon_name].pwm_enable_path(ch.pwm_index))
            .collect();
        for u in &self.unrestored {
            if !paths.contains(&u.enable_path) {
                paths.push(u.enable_path.clone());
            }
        }
        paths
    }

    /// Switch configured channels to manual control. Call only after the
    /// failsafe guard and panic hook are in place.
    pub fn take_control(&self) -> Result<()> {
        for ch in &self.channels {
            let dev = &self.devices[&ch.hwmon_name];
            let original = dev.read_pwm_enable(ch.pwm_index)?;
            if self.dry_run {
                eprintln!(
                    "fand: [dry-run] would set pwm{}_enable {original} → {MANUAL}",
                    ch.pwm_index
                );
            } else {
                eprintln!(
                    "fand: taking manual control of {} (pwm{}_enable {original} → {MANUAL})",
                    ch.name, ch.pwm_index
                );
                dev.write_pwm_enable(ch.pwm_index, MANUAL)?;
            }
        }
        Ok(())
    }

    /// Re-read the config file and hot-apply it (ReloadConfig / SIGHUP).
    pub fn reload_from_disk(&mut self) -> Result<()> {
        let path = self
            .config_path
            .clone()
            .context("daemon has no config path to reload from")?;
        let toml = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        self.reload(&toml)
    }

    /// Apply a new config without restarting. Order matters for safety:
    /// nothing is written to hardware until the whole new config has parsed,
    /// validated, and resolved against live hardware; the failsafe list is
    /// widened to the union of old+new channels before any enable write, so
    /// a crash mid-transition still restores everything. On error the
    /// running engine is left untouched.
    pub fn reload(&mut self, toml_text: &str) -> Result<()> {
        let cfg = Config::from_toml_str(toml_text).map_err(|e| anyhow::anyhow!("{e}"))?;
        let controlled: BTreeSet<String> = self.channels.iter().map(|c| c.name.clone()).collect();
        let mut new = Engine::build(&cfg, toml_text, &self.hwmon_root, self.dry_run, &controlled)?;

        // A kept channel must keep its hardware binding: "pwm2" on a
        // different chip is a different fan — treating it as the same one
        // would skip its liveness probe and strand the old header in
        // manual mode. (Nothing written to hardware yet; safe to bail.)
        for nch in &new.channels {
            if let Some(och) = self.channels.iter().find(|c| c.name == nch.name) {
                if och.hwmon_name != nch.hwmon_name {
                    bail!(
                        "channel `{}`: hwmon_name changed (`{}` → `{}`) — hardware bindings \
                         cannot change across a hot reload; restart fand instead",
                        nch.name,
                        och.hwmon_name,
                        nch.hwmon_name
                    );
                }
            }
        }

        if let Some(shared) = &self.failsafe_paths {
            let mut union = self.enable_paths();
            for p in new.enable_paths() {
                if !union.contains(&p) {
                    union.push(p);
                }
            }
            shared.set(union);
        }

        // Take manual control of channels this config adds. On failure,
        // hand back what was already switched and keep the old config.
        let mut switched: Vec<usize> = Vec::new();
        for (i, ch) in new.channels.iter().enumerate() {
            if controlled.contains(&ch.name) {
                continue;
            }
            let dev = &new.devices[&ch.hwmon_name];
            if self.dry_run {
                eprintln!("fand: [dry-run] would take manual control of {}", ch.name);
                continue;
            }
            match dev.write_pwm_enable(ch.pwm_index, MANUAL) {
                Ok(()) => {
                    eprintln!("fand: taking manual control of {} (reload)", ch.name);
                    switched.push(i);
                    // This header is ours again: any stale stuck-manual
                    // entry for it must go, or the retry below would hand
                    // a channel we just took over back to firmware.
                    let enable_path = dev.pwm_enable_path(ch.pwm_index);
                    self.unrestored.retain(|u| u.enable_path != enable_path);
                }
                Err(e) => {
                    for &j in &switched {
                        let c = &new.channels[j];
                        let dev = &new.devices[&c.hwmon_name];
                        if let Err(e2) = dev.write_pwm_enable(c.pwm_index, FIRMWARE_AUTO) {
                            eprintln!(
                                "fand: FAILED to roll back new channel {} to firmware auto: \
                                 {e2:#} — keeping it on the exit restore list",
                                c.name
                            );
                            let u = park_unrestored(&c.name, dev, c.pwm_index);
                            if !self.unrestored.contains(&u) {
                                self.unrestored.push(u);
                            }
                        }
                    }
                    if let Some(shared) = &self.failsafe_paths {
                        shared.set(self.enable_paths());
                    }
                    return Err(e).with_context(|| {
                        format!(
                            "taking control of new channel `{}` — reload aborted, \
                             previous config still active",
                            ch.name
                        )
                    });
                }
            }
        }

        // Hand back channels the new config drops. A failed hand-back
        // leaves real hardware in manual mode, so the channel's enable
        // path must survive the switch to `new` below — otherwise no exit
        // path would ever restore it.
        let new_names: BTreeSet<&str> = new.channels.iter().map(|c| c.name.as_str()).collect();
        let mut unrestored = std::mem::take(&mut self.unrestored);

        // Any reload is a fresh chance to hand earlier stuck channels back
        // to firmware (re-added ones were already removed above).
        unrestored.retain(|u| {
            match crate::hwmon::write_sysfs(&u.enable_path, &FIRMWARE_AUTO.to_string()) {
                Ok(()) => {
                    eprintln!("fand: {}: firmware auto restored on retry", u.name);
                    false
                }
                Err(e) => {
                    eprintln!("fand: {}: still stuck in manual mode: {e:#}", u.name);
                    true
                }
            }
        });

        for ch in &self.channels {
            if new_names.contains(ch.name.as_str()) {
                continue;
            }
            if self.dry_run {
                eprintln!("fand: [dry-run] would restore firmware auto on {}", ch.name);
            } else {
                let dev = &self.devices[&ch.hwmon_name];
                match dev.write_pwm_enable(ch.pwm_index, FIRMWARE_AUTO) {
                    Ok(()) => eprintln!(
                        "fand: {}: dropped from config — firmware auto restored",
                        ch.name
                    ),
                    Err(e) => {
                        eprintln!(
                            "fand: FAILED to restore firmware auto on dropped channel {}: {e:#} \
                             — keeping it on the exit restore list",
                            ch.name
                        );
                        let u = park_unrestored(&ch.name, dev, ch.pwm_index);
                        if !unrestored.contains(&u) {
                            unrestored.push(u);
                        }
                    }
                }
            }
        }
        new.unrestored = unrestored;

        // Overrides survive when their channel still exists and their pin
        // is still legal under the new floors.
        for (name, o) in std::mem::take(&mut self.overrides) {
            match new.channels.iter().find(|c| c.name == name) {
                Some(ch) if o.pwm >= ch.min_pwm => {
                    new.overrides.insert(name, o);
                }
                _ => eprintln!("fand: {name}: active override dropped by config reload"),
            }
        }

        new.failsafe_paths = self.failsafe_paths.clone();
        new.config_path = self.config_path.clone();
        new.config_generation = self.config_generation.wrapping_add(1);
        // Same process, same instance — `build` drew a fresh token for
        // `new`, but a reload must not look like a restart to clients.
        new.instance = self.instance;
        *self = new;
        if let Some(shared) = &self.failsafe_paths {
            shared.set(self.enable_paths());
        }
        eprintln!(
            "fand: config applied: {} sensor(s), {} curve(s), {} channel(s)",
            cfg.sensors.len(),
            cfg.curves.len(),
            cfg.channels.len()
        );
        Ok(())
    }

    /// Current config identity — what a client's `expected` must match.
    fn config_version(&self) -> ConfigVersion {
        ConfigVersion {
            instance: self.instance,
            generation: self.config_generation,
        }
    }

    /// Compare-and-set config write. The version compare happens before
    /// anything is parsed or applied, so a conflict leaves memory, disk,
    /// generation, overrides and hardware exactly as they were. After the
    /// compare: hot-apply, then persist (apply-then-persist order means a
    /// config that fails against live hardware never lands on disk; a
    /// persist failure after a successful apply is still a successful
    /// mutation and is reported as such). Returns the wire outcome plus
    /// whether control targets changed.
    fn set_config(&mut self, toml_text: &str, expected: ConfigVersion) -> (SetConfigResult, bool) {
        let current = self.config_version();
        if expected != current {
            eprintln!(
                "fand: set_config conflict: client expected {expected}, daemon is at {current}"
            );
            return (SetConfigResult::Conflict { current }, false);
        }
        if let Err(e) = self.reload(toml_text) {
            return (
                SetConfigResult::Rejected {
                    error: format!("{e:#}"),
                },
                false,
            );
        }
        let toml = self.config_toml.clone();
        let version = self.config_version();
        if self.dry_run {
            eprintln!("fand: [dry-run] config applied in memory only, not persisted");
            return (
                SetConfigResult::Applied {
                    toml,
                    version,
                    persistence: Persistence::DryRun,
                },
                true,
            );
        }
        // No config path only happens for test engines — same in-memory
        // semantics as dry-run.
        let Some(path) = self.config_path.clone() else {
            return (
                SetConfigResult::Applied {
                    toml,
                    version,
                    persistence: Persistence::DryRun,
                },
                true,
            );
        };
        match persist_config(&path, toml_text) {
            Ok(()) => {
                eprintln!("fand: config persisted to {}", path.display());
                (
                    SetConfigResult::Applied {
                        toml,
                        version,
                        persistence: Persistence::Persisted,
                    },
                    true,
                )
            }
            Err(e) => (
                SetConfigResult::AppliedButNotPersisted {
                    toml,
                    version,
                    error: format!(
                        "config APPLIED to the running daemon but could not be \
                         persisted to {}: {e:#} — a daemon restart will revert it",
                        path.display()
                    ),
                },
                true,
            ),
        }
    }

    /// Tick until `shutdown` is set (SIGTERM/SIGINT), publishing a status
    /// snapshot to `hub` each tick and serving client `commands` between
    /// ticks. On any tick error: fans to full, then propagate — the
    /// caller's guard restores auto.
    pub fn run(
        &mut self,
        shutdown: &AtomicBool,
        reload: &AtomicBool,
        hub: &StatusHub,
        commands: &Receiver<EngineCommand>,
    ) -> Result<()> {
        while !shutdown.load(Ordering::Relaxed) {
            // swap(false) reads and clears the SIGHUP flag in one step.
            if reload.swap(false, Ordering::Relaxed) {
                eprintln!("fand: SIGHUP — reloading config");
                if let Err(e) = self.reload_from_disk() {
                    eprintln!("fand: reload failed: {e:#} — keeping previous config");
                }
            }
            match self.tick_once() {
                Ok(status) => hub.publish(status),
                Err(e) => {
                    self.failsafe();
                    return Err(e.context(
                        "control tick failed — drove fans to full; firmware auto restored on exit",
                    ));
                }
            }
            self.idle(shutdown, reload, commands);
        }
        eprintln!("fand: shutdown requested");
        Ok(())
    }

    /// Wait out the tick interval, serving client commands as they arrive.
    /// Returns early when a command changed control targets (so the caller
    /// re-ticks immediately) or shutdown is requested. The 200 ms cap on
    /// each wait bounds how long a signal can go unnoticed.
    fn idle(
        &mut self,
        shutdown: &AtomicBool,
        reload: &AtomicBool,
        commands: &Receiver<EngineCommand>,
    ) {
        const SLICE: Duration = Duration::from_millis(200);
        let deadline = Instant::now() + self.tick;
        while !shutdown.load(Ordering::Relaxed) && !reload.load(Ordering::Relaxed) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            if remaining.is_zero() {
                return;
            }
            match commands.recv_timeout(remaining.min(SLICE)) {
                Ok(cmd) => {
                    if self.handle_command(cmd) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    // No senders left (server thread gone) — plain sleep so
                    // this loop does not spin.
                    thread::sleep(remaining.min(SLICE));
                }
            }
        }
    }

    /// Handle one client command on the engine thread; returns true when
    /// control targets changed and the loop should re-tick immediately.
    fn handle_command(&mut self, cmd: EngineCommand) -> bool {
        let (response, retick) = match cmd.cmd {
            Command::GetConfig => (
                Response::ok(ResponseData::Config {
                    toml: self.config_toml.clone(),
                    generation: self.config_generation,
                    instance: self.instance,
                }),
                false,
            ),
            Command::SetOverride {
                channel,
                pwm,
                ttl_seconds,
            } => match self.set_override(&channel, pwm, ttl_seconds) {
                Ok(ttl) => {
                    eprintln!("fand: {channel}: override pwm {pwm} for {ttl}s");
                    (Response::ok_empty(), true)
                }
                Err(e) => (Response::err(format!("{e:#}")), false),
            },
            Command::ClearOverride { channel } => match self.clear_override(&channel) {
                Ok(existed) => {
                    if existed {
                        eprintln!("fand: {channel}: override cleared — back to curve");
                    }
                    (Response::ok_empty(), existed)
                }
                Err(e) => (Response::err(format!("{e:#}")), false),
            },
            Command::ReloadConfig => match self.reload_from_disk() {
                Ok(()) => (Response::ok_empty(), true),
                Err(e) => (Response::err(format!("{e:#}")), false),
            },
            Command::SetConfig { toml, expected } => {
                let (result, retick) = self.set_config(&toml, expected);
                (Response::ok(ResponseData::SetConfig(result)), retick)
            }
            // GetStatus/SubscribeStatus are answered by the server threads
            // straight from the hub and never reach this channel.
            Command::GetStatus | Command::SubscribeStatus => (
                Response::err("internal: status commands are not engine commands"),
                false,
            ),
        };
        // A dead client is the connection thread's problem, not ours.
        let _ = cmd.reply.send(response);
        retick
    }

    /// Validate and store an override. The floor check is the safety-
    /// critical part: a channel can never be pinned below its min_pwm, which
    /// itself can never sit below the header's declared hard_min_pwm.
    /// Returns the clamped TTL actually applied.
    fn set_override(&mut self, channel: &str, pwm: u8, ttl_seconds: u64) -> Result<u64> {
        let ch = self.find_channel(channel)?;
        let floor = ch.min_pwm;
        if pwm < floor {
            bail!(
                "pwm {pwm} is below channel `{channel}`'s floor {floor} — refusing \
                 (overrides cannot push a fan into its stall region)"
            );
        }
        let ttl = ttl_seconds.clamp(1, MAX_OVERRIDE_TTL_S);
        self.overrides.insert(
            channel.to_string(),
            Override {
                pwm,
                expires_at: Instant::now() + Duration::from_secs(ttl),
            },
        );
        Ok(ttl)
    }

    /// Ok(true) if an override was removed, Ok(false) if the channel exists
    /// but had none; unknown channels are an error (likely a typo).
    fn clear_override(&mut self, channel: &str) -> Result<bool> {
        self.find_channel(channel)?;
        Ok(self.overrides.remove(channel).is_some())
    }

    fn find_channel(&self, channel: &str) -> Result<&Channel> {
        self.channels
            .iter()
            .find(|c| c.name == channel)
            .with_context(|| {
                let known: Vec<&str> = self.channels.iter().map(|c| c.name.as_str()).collect();
                format!(
                    "unknown channel `{channel}` (configured: {})",
                    known.join(", ")
                )
            })
    }

    fn tick_once(&mut self) -> Result<Status> {
        let temps = read_temps(&self.sensors, &self.devices, self.gpu.as_ref())?;
        let now = Instant::now();
        let mut channel_status = BTreeMap::new();
        let mut newly_faulted = Vec::new();
        for ch in &mut self.channels {
            if ch.faulted {
                let rpm = self.devices[&ch.hwmon_name].read_fan_rpm(ch.pwm_index)?;
                channel_status.insert(
                    ch.name.clone(),
                    ChannelStatus {
                        rpm,
                        current_pwm: 0,
                        target_pwm: 0,
                        mode: "faulted".to_string(),
                        override_remaining_s: None,
                    },
                );
                continue;
            }
            // The curve tree is evaluated even under an override: the
            // smoothing windows stay warm, and status keeps reporting what
            // the channel would do on its own. The per-channel offset is
            // part of that curve-side target (the ramp still floors it to
            // min_pwm afterwards, so a negative offset can't stall a fan).
            let curve_out = ch
                .tree
                .eval(&temps, now)
                .with_context(|| format!("channel `{}`", ch.name))?;
            let raw_target = apply_offset(curve_out, ch.offset_pwm);

            let (ramp_target, mode, override_remaining_s) = match self.overrides.get(&ch.name) {
                Some(o) if now >= o.expires_at => {
                    eprintln!("fand: {}: override expired — back to curve", ch.name);
                    self.overrides.remove(&ch.name);
                    (raw_target, "curve", None)
                }
                Some(o) => {
                    let remaining = o.expires_at.duration_since(now).as_secs();
                    (o.pwm, "override", Some(remaining.max(1)))
                }
                None => (raw_target, "curve", None),
            };
            // Read the tach before deciding: the spin-up needs to know
            // whether the fan is actually turning.
            let rpm = self.devices[&ch.hwmon_name]
                .read_fan_rpm(ch.pwm_index)
                .with_context(|| format!("channel `{}`: reading rpm", ch.name))?;

            let pwm = match ch.spinup.step(ramp_target, rpm, now) {
                SpinupOutcome::Running(pwm) => pwm,
                SpinupOutcome::Starting(pwm) => {
                    eprintln!(
                        "fand: {}: fan reads 0 rpm at a duty of {ramp_target} — forcing pwm {pwm}",
                        ch.name
                    );
                    pwm
                }
                SpinupOutcome::Faulted => {
                    eprintln!(
                        "fand: {}: fan never started, even at full — handing the header back \
                         to firmware auto (a config reload re-arms it)",
                        ch.name
                    );
                    ch.faulted = true;
                    newly_faulted.push(ch.name.clone());
                    channel_status.insert(
                        ch.name.clone(),
                        ChannelStatus {
                            rpm,
                            current_pwm: 0,
                            target_pwm: raw_target,
                            mode: "faulted".to_string(),
                            override_remaining_s: None,
                        },
                    );
                    continue;
                }
            };

            if ch.last_written != Some(pwm) {
                if self.dry_run {
                    eprintln!(
                        "fand: [dry-run] {}: would write pwm {pwm} (curve target {raw_target})",
                        ch.name
                    );
                } else {
                    self.devices[&ch.hwmon_name].write_pwm(ch.pwm_index, pwm)?;
                    eprintln!("fand: {}: pwm {pwm} (curve target {raw_target})", ch.name);
                }
                ch.last_written = Some(pwm);
            }

            channel_status.insert(
                ch.name.clone(),
                ChannelStatus {
                    rpm,
                    current_pwm: pwm,
                    target_pwm: raw_target,
                    mode: mode.to_string(),
                    override_remaining_s,
                },
            );
        }

        for name in newly_faulted {
            self.overrides.remove(&name);
            self.release_to_firmware(&name);
        }

        Ok(Status {
            temps,
            channels: channel_status,
            config_generation: self.config_generation,
            instance: self.instance,
        })
    }

    /// Hand one channel's header back to firmware auto, mid-run. A failed
    /// hand-back parks the header at full and keeps it on the exit restore
    /// list, exactly as a failed reload hand-back does.
    fn release_to_firmware(&mut self, name: &str) {
        let Some(ch) = self.channels.iter().find(|c| c.name == name) else {
            return;
        };
        if self.dry_run {
            eprintln!("fand: [dry-run] would restore firmware auto on {name}");
            return;
        }
        let dev = &self.devices[&ch.hwmon_name];
        if let Err(e) = dev.write_pwm_enable(ch.pwm_index, FIRMWARE_AUTO) {
            eprintln!("fand: FAILED to restore firmware auto on faulted {name}: {e:#}");
            let u = park_unrestored(name, dev, ch.pwm_index);
            if !self.unrestored.contains(&u) {
                self.unrestored.push(u);
            }
        }
    }

    /// Best effort: full duty on every controlled channel. Restoring
    /// pwmN_enable is the guard's job, after this.
    fn failsafe(&self) {
        if self.dry_run {
            eprintln!("fand: [dry-run] would drive all controlled fans to full");
            return;
        }
        eprintln!("fand: FAILSAFE — driving all controlled fans to pwm {FAILSAFE_PWM}");
        for ch in &self.channels {
            if let Err(e) = self.devices[&ch.hwmon_name].write_pwm(ch.pwm_index, FAILSAFE_PWM) {
                eprintln!("fand: FAILED failsafe write on {}: {e:#}", ch.name);
            }
        }
        // Channels stuck in manual mode after a failed hand-back are still
        // ours: if the exit restore fails again they'd otherwise sit at
        // their last duty forever, so park them at full blast too.
        for u in &self.unrestored {
            if let Err(e) = crate::hwmon::write_sysfs(&u.pwm_path, &FAILSAFE_PWM.to_string()) {
                eprintln!(
                    "fand: FAILED failsafe write on unrestored {}: {e:#}",
                    u.name
                );
            }
        }
    }
}

/// 64 random bits identifying this daemon process to clients, drawn from
/// the OS (`/dev/urandom` — collision resistance is what's needed, not
/// secrecy). Instance identity is correctness-critical: config versions
/// are compared by (instance, generation), so an unreadable entropy
/// source fails daemon startup rather than degrading to a weak token.
/// Zero is reserved for defaulted payloads from before the field existed
/// and is redrawn (p = 2⁻⁶⁴).
fn random_instance() -> Result<u64> {
    use std::io::Read as _;
    let mut urandom = std::fs::File::open("/dev/urandom")
        .context("opening /dev/urandom (required for the daemon instance token)")?;
    loop {
        let mut bytes = [0u8; 8];
        urandom
            .read_exact(&mut bytes)
            .context("reading /dev/urandom")?;
        let token = u64::from_ne_bytes(bytes);
        if token != 0 {
            return Ok(token);
        }
    }
}

/// Save the config without ever leaving a broken file behind. The old file
/// is copied to `.bak`, the new text goes into a temp file, and the temp
/// file is then renamed over the real one.
///
/// Each `sync_all` waits until the data is really on disk. Without it, a
/// power cut right after saving can leave an empty config.toml: the disk
/// may record the rename before it records the file's contents. Syncing
/// the folder afterwards makes sure the rename itself is saved too.
fn persist_config(path: &Path, toml_text: &str) -> Result<()> {
    use std::fs::File;
    use std::io::Write as _;

    if path.exists() {
        let bak = path.with_extension("toml.bak");
        std::fs::copy(path, &bak).with_context(|| format!("backing up to {}", bak.display()))?;
        File::open(&bak)
            .and_then(|f| f.sync_all())
            .with_context(|| format!("syncing {}", bak.display()))?;
    }
    let tmp = path.with_extension("toml.tmp");
    let mut file = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    file.write_all(toml_text.as_bytes())
        .and_then(|()| file.sync_all())
        .with_context(|| format!("writing {}", tmp.display()))?;
    drop(file);
    std::fs::rename(&tmp, path).with_context(|| format!("renaming into {}", path.display()))?;
    // The new config is already in place at this point. If the folder sync
    // fails, don't report "not saved", because that would be wrong. Just
    // warn that it might not survive a power cut.
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        if let Err(e) = File::open(dir).and_then(|d| d.sync_all()) {
            eprintln!(
                "fand: config written but syncing {} failed: {e} — it may not survive \
                 a power loss",
                dir.display()
            );
        }
    }
    Ok(())
}

/// Read every configured sensor, applying the plausibility window. Any
/// error here is a sensor failure and must escalate to the failsafe.
fn read_temps(
    sensors: &BTreeMap<String, SensorSource>,
    devices: &BTreeMap<String, HwmonDevice>,
    gpu: Option<&Gpu>,
) -> Result<BTreeMap<String, f64>> {
    let mut temps = BTreeMap::new();
    for (name, source) in sensors {
        let temp = match source {
            SensorSource::Hwmon { hwmon_name, input } => devices[hwmon_name].read_temp_c(input),
            SensorSource::Nvml { device_index } => gpu
                .context("NVML sensor configured but NVML not initialized")?
                .read_temp_c(*device_index),
        }
        .with_context(|| format!("sensor `{name}`"))?;
        if temp <= TEMP_PLAUSIBLE_MIN_C || temp >= TEMP_PLAUSIBLE_MAX_C {
            bail!("sensor `{name}`: implausible reading {temp:.1} °C");
        }
        temps.insert(name.clone(), temp);
    }
    Ok(temps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failsafe::FailsafeGuard;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// Fake /sys/class/hwmon with an nct6799 (fan1 + fan2 live) and a
    /// k10temp.
    fn fake_sysfs() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let nct = dir.path().join("hwmon0");
        fs::create_dir(&nct).unwrap();
        fs::write(nct.join("name"), "nct6799\n").unwrap();
        fs::write(nct.join("fan1_input"), "900\n").unwrap();
        fs::write(nct.join("pwm1"), "100\n").unwrap();
        fs::write(nct.join("pwm1_enable"), "5\n").unwrap();
        fs::write(nct.join("fan2_input"), "789\n").unwrap();
        fs::write(nct.join("pwm2"), "128\n").unwrap();
        fs::write(nct.join("pwm2_enable"), "5\n").unwrap();
        let k10 = dir.path().join("hwmon1");
        fs::create_dir(&k10).unwrap();
        fs::write(k10.join("name"), "k10temp\n").unwrap();
        fs::write(k10.join("temp1_input"), "54000\n").unwrap();
        dir
    }

    // smoothing_seconds = tick_seconds → 1-tick window, so smoothing is a
    // pass-through and expected pwm values are easy to compute by hand.
    const TEST_CONFIG: &str = r#"
        [daemon]
        tick_seconds = 2

        [sensors.cpu]
        kind = "hwmon"
        hwmon_name = "k10temp"
        input = "temp1_input"

        [curves.c]
        kind = "graph"
        sensor = "cpu"
        points = [[40, 80], [70, 200]]

        [channels.pwm2]
        hwmon_name = "nct6799"
        curve = "c"
        min_pwm = 70
        hard_min_pwm = 60
        smoothing_seconds = 2
    "#;

    fn engine(root: &tempfile::TempDir) -> Engine {
        let cfg = Config::from_toml_str(TEST_CONFIG).unwrap();
        Engine::from_config(&cfg, TEST_CONFIG, root.path(), false).unwrap()
    }

    fn read(root: &tempfile::TempDir, file: &str) -> String {
        fs::read_to_string(root.path().join("hwmon0").join(file)).unwrap()
    }

    #[test]
    fn builds_from_config_against_fake_sysfs() {
        let root = fake_sysfs();
        let e = engine(&root);
        assert_eq!(e.channels.len(), 1);
        assert_eq!(e.channels[0].pwm_index, 2);
    }

    #[test]
    fn dead_channel_is_refused() {
        let root = fake_sysfs();
        fs::write(root.path().join("hwmon0/fan2_input"), "0\n").unwrap();
        let cfg = Config::from_toml_str(TEST_CONFIG).unwrap();
        let Err(err) = Engine::from_config(&cfg, TEST_CONFIG, root.path(), false) else {
            panic!("dead channel must be refused");
        };
        assert!(err.to_string().contains("dead header"), "{err:#}");
    }

    #[test]
    fn missing_chip_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let cfg = Config::from_toml_str(TEST_CONFIG).unwrap();
        assert!(Engine::from_config(&cfg, TEST_CONFIG, root.path(), false).is_err());
    }

    #[test]
    fn take_control_writes_manual_and_guard_restores_auto() {
        let root = fake_sysfs();
        let e = engine(&root);
        e.take_control().unwrap();
        assert_eq!(read(&root, "pwm2_enable"), "1");

        drop(FailsafeGuard::new(SharedPaths::new(e.enable_paths())));
        assert_eq!(read(&root, "pwm2_enable"), "5");
    }

    #[test]
    fn tick_writes_curve_pwm() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        // 54 °C on (40,80)-(70,200) interpolates to 136; ramp starts at the
        // firmware pwm 128 and 136 is within one max_step_up.
        e.tick_once().unwrap();
        assert_eq!(read(&root, "pwm2"), "136");
    }

    #[test]
    fn tick_applies_channel_offset() {
        let root = fake_sysfs();
        // 54 °C → curve 136; +20 offset → target 156, reported as such.
        let offset_config = TEST_CONFIG.replace("min_pwm = 70", "min_pwm = 70\noffset_pwm = 20");
        let cfg = Config::from_toml_str(&offset_config).unwrap();
        let mut e = Engine::from_config(&cfg, &offset_config, root.path(), false).unwrap();
        let status = e.tick_once().unwrap();
        assert_eq!(status.channels["pwm2"].target_pwm, 156);
        // Ramp from firmware pwm 128, one max_step_up of 10.
        assert_eq!(read(&root, "pwm2"), "138");
    }

    #[test]
    fn negative_offset_cannot_push_below_min_pwm() {
        let root = fake_sysfs();
        // Curve 136 with a −100 offset → 36, but min_pwm 70 floors it. Ramp
        // from 128 steps down toward the floor, never under it.
        let offset_config = TEST_CONFIG.replace("min_pwm = 70", "min_pwm = 70\noffset_pwm = -100");
        let cfg = Config::from_toml_str(&offset_config).unwrap();
        let mut e = Engine::from_config(&cfg, &offset_config, root.path(), false).unwrap();
        let status = e.tick_once().unwrap();
        assert_eq!(
            status.channels["pwm2"].target_pwm, 36,
            "offset applied pre-floor"
        );
        assert!(
            status.channels["pwm2"].current_pwm >= 70,
            "ramp holds the floor"
        );
    }

    #[test]
    fn tick_evaluates_mix_curve_tree() {
        let root = fake_sysfs();
        // Two graph curves on the same sensor with different shapes; the
        // mix takes the max of their outputs. At 54 °C: c → 136, hot → 156.
        let mix_config = TEST_CONFIG.replace("curve = \"c\"", "curve = \"m\"")
            + r#"
        [curves.hot]
        kind = "graph"
        sensor = "cpu"
        points = [[40, 100], [70, 220]]

        [curves.m]
        kind = "mix"
        curves = ["c", "hot"]
    "#;
        let cfg = Config::from_toml_str(&mix_config).unwrap();
        let mut e = Engine::from_config(&cfg, &mix_config, root.path(), false).unwrap();
        let status = e.tick_once().unwrap();
        assert_eq!(status.channels["pwm2"].target_pwm, 156);
        // Ramp starts at firmware pwm 128, limited to one max_step_up of 10.
        assert_eq!(read(&root, "pwm2"), "138");
    }

    /// TEST_CONFIG with a ±3 °C hysteresis band on the curve (no response
    /// time — engine tests can't fast-forward the dwell clock).
    fn hysteresis_config() -> String {
        TEST_CONFIG.replace(
            "points = [[40, 80], [70, 200]]",
            "points = [[40, 80], [70, 200]]\n        hysteresis_up = 3.0\n        hysteresis_down = 3.0",
        )
    }

    #[test]
    fn hysteresis_holds_target_inside_band() {
        let root = fake_sysfs();
        let toml = hysteresis_config();
        let cfg = Config::from_toml_str(&toml).unwrap();
        let mut e = Engine::from_config(&cfg, &toml, root.path(), false).unwrap();
        e.tick_once().unwrap(); // anchors the filter at 54 °C → 136
        assert_eq!(read(&root, "pwm2"), "136");

        // +1.5 °C stays inside the band: target and pwm unchanged.
        fs::write(root.path().join("hwmon1/temp1_input"), "55500\n").unwrap();
        let status = e.tick_once().unwrap();
        assert_eq!(status.channels["pwm2"].target_pwm, 136);
        assert_eq!(read(&root, "pwm2"), "136");

        // +4 °C clears the band: curve sees 58 °C → target 152, ramp steps 10.
        fs::write(root.path().join("hwmon1/temp1_input"), "58000\n").unwrap();
        let status = e.tick_once().unwrap();
        assert_eq!(status.channels["pwm2"].target_pwm, 152);
        assert_eq!(read(&root, "pwm2"), "146");
    }

    #[test]
    fn reload_resets_hysteresis_state() {
        let root = fake_sysfs();
        let toml = hysteresis_config();
        let cfg = Config::from_toml_str(&toml).unwrap();
        let mut e = Engine::from_config(&cfg, &toml, root.path(), false).unwrap();
        e.tick_once().unwrap(); // anchored at 54 °C
        fs::write(root.path().join("hwmon1/temp1_input"), "55500\n").unwrap();
        assert_eq!(
            e.tick_once().unwrap().channels["pwm2"].target_pwm,
            136,
            "held"
        );

        // Reload rebuilds the curve tree: the filter re-anchors at the
        // current 55.5 °C instead of keeping the held 54 °C.
        e.reload(&toml).unwrap();
        assert_eq!(e.tick_once().unwrap().channels["pwm2"].target_pwm, 142);
    }

    #[test]
    fn trigger_channel_latches_across_ticks_and_resets_on_reload() {
        let root = fake_sysfs();
        // No response_seconds — engine tests can't fast-forward the dwell.
        let toml = TEST_CONFIG.replace("curve = \"c\"", "curve = \"t\"")
            + r#"
        [curves.t]
        kind = "trigger"
        sensor = "cpu"
        idle_temp = 40
        idle_pwm = 90
        load_temp = 60
        load_pwm = 200
    "#;
        let cfg = Config::from_toml_str(&toml).unwrap();
        let mut e = Engine::from_config(&cfg, &toml, root.path(), false).unwrap();

        // 54 °C sits inside the 40–60 deadband → first-sample rule: idle.
        let status = e.tick_once().unwrap();
        assert_eq!(status.channels["pwm2"].target_pwm, 90, "starts idle");
        assert_eq!(status.channels["pwm2"].mode, "curve");

        fs::write(root.path().join("hwmon1/temp1_input"), "65000\n").unwrap();
        let status = e.tick_once().unwrap();
        assert_eq!(
            status.channels["pwm2"].target_pwm, 200,
            "65 °C ≥ load_temp: flips"
        );

        fs::write(root.path().join("hwmon1/temp1_input"), "50000\n").unwrap();
        let status = e.tick_once().unwrap();
        assert_eq!(
            status.channels["pwm2"].target_pwm, 200,
            "deadband holds load"
        );

        // Reload rebuilds the curve tree: the fresh latch sees 50 °C in the
        // deadband and starts idle again (first-sample rule).
        e.reload(&toml).unwrap();
        assert_eq!(e.tick_once().unwrap().channels["pwm2"].target_pwm, 90);
    }

    #[test]
    fn tick_reports_status() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        let status = e.tick_once().unwrap();
        assert_eq!(status.temps["cpu"], 54.0);
        let ch = &status.channels["pwm2"];
        assert_eq!(ch.rpm, 789);
        assert_eq!(ch.current_pwm, 136);
        assert_eq!(ch.target_pwm, 136);
        assert_eq!(ch.mode, "curve");
    }

    #[test]
    fn steady_state_stops_rewriting() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        e.tick_once().unwrap();
        assert_eq!(e.channels[0].last_written, Some(136));
        // Same temp again: pwm unchanged, and last_written dedupes the write.
        fs::write(root.path().join("hwmon0/pwm2"), "0\n").unwrap();
        e.tick_once().unwrap();
        assert_eq!(read(&root, "pwm2"), "0\n", "no rewrite expected");
    }

    #[test]
    fn implausible_low_temp_is_sensor_failure() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        fs::write(root.path().join("hwmon1/temp1_input"), "-5000\n").unwrap();
        let err = e.tick_once().unwrap_err();
        assert!(err.to_string().contains("implausible"), "{err:#}");
    }

    #[test]
    fn implausible_high_temp_is_sensor_failure() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        fs::write(root.path().join("hwmon1/temp1_input"), "120000\n").unwrap();
        assert!(e.tick_once().is_err());
    }

    #[test]
    fn unreadable_sensor_is_sensor_failure() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        fs::remove_file(root.path().join("hwmon1/temp1_input")).unwrap();
        assert!(e.tick_once().is_err());
    }

    #[test]
    fn get_config_returns_verbatim_toml() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let retick = e.handle_command(EngineCommand {
            cmd: Command::GetConfig,
            reply: reply_tx,
        });
        assert!(!retick, "get_config must not force a re-tick");
        let resp = reply_rx.try_recv().unwrap();
        assert!(resp.ok);
        let Some(ResponseData::Config {
            toml,
            generation,
            instance,
        }) = resp.data
        else {
            panic!("expected config data, got {resp:?}");
        };
        assert_eq!(toml, TEST_CONFIG);
        assert_eq!(generation, 0, "fresh engine starts at generation 0");
        assert_eq!(
            instance, e.instance,
            "config response must carry the same instance as status frames"
        );
    }

    #[test]
    fn config_generation_bumps_on_reload_and_shows_in_status() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        assert_eq!(e.tick_once().unwrap().config_generation, 0);

        let hotter = TEST_CONFIG.replace("[[40, 80], [70, 200]]", "[[40, 90], [70, 210]]");
        e.reload(&hotter).unwrap();
        assert_eq!(e.config_generation, 1);
        assert_eq!(e.tick_once().unwrap().config_generation, 1);

        // A failed reload must not bump: no config change happened.
        assert!(e.reload("not toml").is_err());
        assert_eq!(e.config_generation, 1);
    }

    /// Reload is the same process — the instance token must not change,
    /// or clients would refetch and treat the reload as a restart. Two
    /// separately built engines (= two daemon lifetimes) must differ, so
    /// their generation counters are never compared with each other.
    #[test]
    fn instance_survives_reload_and_differs_between_engines() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        let before = e.instance;
        let hotter = TEST_CONFIG.replace("[[40, 80], [70, 200]]", "[[40, 90], [70, 210]]");
        e.reload(&hotter).unwrap();
        assert_eq!(e.instance, before, "reload must keep the instance token");
        assert_eq!(e.tick_once().unwrap().instance, before);

        let other = engine(&root);
        assert_ne!(other.instance, before, "each engine draws its own token");
    }

    #[test]
    fn unimplemented_command_gets_error_reply() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        e.handle_command(EngineCommand {
            cmd: Command::ReloadConfig,
            reply: reply_tx,
        });
        assert!(!reply_rx.try_recv().unwrap().ok);
    }

    #[test]
    fn override_pins_channel_and_reports_mode() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        e.tick_once().unwrap(); // settle at curve value 136
        let ttl = e.set_override("pwm2", 200, 60).unwrap();
        assert_eq!(ttl, 60);
        let status = e.tick_once().unwrap();
        let ch = &status.channels["pwm2"];
        // Ramp limits the step: 136 + max_step_up(10) = 146, heading to 200.
        assert_eq!(ch.current_pwm, 146);
        assert_eq!(ch.mode, "override");
        assert!(ch.override_remaining_s.is_some());
        // target_pwm still shows the curve's own opinion.
        assert_eq!(ch.target_pwm, 136);
    }

    #[test]
    fn expired_override_returns_to_curve() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        e.tick_once().unwrap();
        e.overrides.insert(
            "pwm2".into(),
            Override {
                pwm: 200,
                expires_at: Instant::now() - Duration::from_secs(1),
            },
        );
        let status = e.tick_once().unwrap();
        let ch = &status.channels["pwm2"];
        assert_eq!(ch.mode, "curve");
        assert_eq!(ch.override_remaining_s, None);
        assert_eq!(ch.current_pwm, 136);
        assert!(e.overrides.is_empty(), "expired override must be dropped");
    }

    #[test]
    fn override_below_floor_is_rejected() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        // TEST_CONFIG pwm2 has min_pwm 70.
        let err = e.set_override("pwm2", 50, 60).unwrap_err();
        assert!(err.to_string().contains("floor 70"), "{err:#}");
        assert!(e.overrides.is_empty());
    }

    #[test]
    fn override_ttl_is_clamped() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        assert_eq!(e.set_override("pwm2", 100, 0).unwrap(), 1);
        assert_eq!(e.set_override("pwm2", 100, 999_999).unwrap(), 3600);
    }

    #[test]
    fn override_unknown_channel_is_rejected() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        let err = e.set_override("pwm9", 100, 60).unwrap_err();
        assert!(err.to_string().contains("unknown channel"), "{err:#}");
        assert!(e.clear_override("pwm9").is_err());
    }

    #[test]
    fn clear_override_restores_curve_mode() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        e.tick_once().unwrap();
        e.set_override("pwm2", 200, 60).unwrap();
        assert!(e.clear_override("pwm2").unwrap());
        assert!(
            !e.clear_override("pwm2").unwrap(),
            "second clear is a no-op"
        );
        let status = e.tick_once().unwrap();
        assert_eq!(status.channels["pwm2"].mode, "curve");
    }

    /// TEST_CONFIG plus a pwm1 channel (the fake sysfs has both headers).
    const TEST_CONFIG_TWO_CHANNELS: &str = r#"
        [daemon]
        tick_seconds = 2

        [sensors.cpu]
        kind = "hwmon"
        hwmon_name = "k10temp"
        input = "temp1_input"

        [curves.c]
        kind = "graph"
        sensor = "cpu"
        points = [[40, 80], [70, 200]]

        [channels.pwm1]
        hwmon_name = "nct6799"
        curve = "c"
        min_pwm = 80
        hard_min_pwm = 80
        smoothing_seconds = 2

        [channels.pwm2]
        hwmon_name = "nct6799"
        curve = "c"
        min_pwm = 70
        hard_min_pwm = 60
        smoothing_seconds = 2
    "#;

    #[test]
    fn reload_applies_new_curve() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        e.tick_once().unwrap();
        assert_eq!(read(&root, "pwm2"), "136");
        // Shift the curve up: 54 °C on (40,90)-(70,210) → 146.
        let hotter = TEST_CONFIG.replace("[[40, 80], [70, 200]]", "[[40, 90], [70, 210]]");
        e.reload(&hotter).unwrap();
        assert_eq!(e.config_toml, hotter, "get_config must serve the new text");
        e.tick_once().unwrap();
        assert_eq!(read(&root, "pwm2"), "146");
    }

    #[test]
    fn reload_rejects_bad_toml_and_keeps_running() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        e.tick_once().unwrap();
        assert!(e.reload("this is not toml").is_err());
        assert!(e
            .reload(&TEST_CONFIG.replace("min_pwm = 70", "min_pwm = 10"))
            .is_err());
        assert_eq!(e.config_toml, TEST_CONFIG, "old config must stay applied");
        e.tick_once().unwrap();
    }

    #[test]
    fn reload_added_channel_is_probed_and_controlled() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        e.take_control().unwrap();
        e.reload(TEST_CONFIG_TWO_CHANNELS).unwrap();
        assert_eq!(
            read(&root, "pwm1_enable"),
            "1",
            "new channel under manual control"
        );
        e.tick_once().unwrap();
        // 54 °C → 136 target; pwm1 ramps from its firmware value 100 by 10.
        assert_eq!(read(&root, "pwm1"), "110");
    }

    #[test]
    fn reload_dead_added_channel_is_refused_and_rolled_back() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        e.take_control().unwrap();
        fs::write(root.path().join("hwmon0/fan1_input"), "0\n").unwrap();
        let err = e.reload(TEST_CONFIG_TWO_CHANNELS).unwrap_err();
        assert!(err.to_string().contains("dead header"), "{err:#}");
        assert_eq!(
            read(&root, "pwm1_enable"),
            "5\n",
            "must stay firmware-controlled"
        );
        e.tick_once().unwrap();
        assert_eq!(e.channels.len(), 1, "old config still active");
    }

    #[test]
    fn reload_zero_read_on_controlled_channel_is_not_a_dead_header() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        e.take_control().unwrap();
        // We hold the channel, so a 0 tach read (e.g. a transient glitch)
        // says nothing about the header and must not fail the reload probe.
        fs::write(root.path().join("hwmon0/fan2_input"), "0\n").unwrap();
        e.reload(TEST_CONFIG).unwrap();
    }

    #[test]
    fn reload_removed_channel_returns_to_firmware() {
        let root = fake_sysfs();
        let cfg = Config::from_toml_str(TEST_CONFIG_TWO_CHANNELS).unwrap();
        let mut e =
            Engine::from_config(&cfg, TEST_CONFIG_TWO_CHANNELS, root.path(), false).unwrap();
        e.take_control().unwrap();
        assert_eq!(read(&root, "pwm1_enable"), "1");
        e.reload(TEST_CONFIG).unwrap();
        assert_eq!(
            read(&root, "pwm1_enable"),
            "5",
            "dropped channel handed back"
        );
        assert_eq!(read(&root, "pwm2_enable"), "1", "kept channel untouched");
    }

    #[test]
    fn reload_keeps_failsafe_paths_in_sync() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        let shared = SharedPaths::new(e.enable_paths());
        e.set_failsafe_paths(shared.clone());
        e.take_control().unwrap();

        e.reload(TEST_CONFIG_TWO_CHANNELS).unwrap();
        let pwm1_path = root.path().join("hwmon0/pwm1_enable");
        assert!(shared.snapshot().contains(&pwm1_path));

        e.reload(TEST_CONFIG).unwrap();
        assert!(!shared.snapshot().contains(&pwm1_path));
    }

    #[test]
    fn unreferenced_sensor_is_neither_resolved_nor_read() {
        let root = fake_sysfs();
        // A defined sensor on a chip that doesn't exist — harmless as long
        // as no channel's curve tree reads it.
        let toml = format!(
            "{TEST_CONFIG}\n[sensors.unused]\nkind = \"hwmon\"\nhwmon_name = \"nochip\"\ninput = \"temp1_input\"\n"
        );
        let cfg = Config::from_toml_str(&toml).unwrap();
        let mut e = Engine::from_config(&cfg, &toml, root.path(), false)
            .expect("unreferenced sensor must not block startup");
        let status = e.tick_once().expect("unreferenced sensor must not be read");
        assert!(status.temps.contains_key("cpu"));
        assert!(!status.temps.contains_key("unused"));
    }

    #[test]
    fn reload_failed_handback_keeps_channel_on_restore_list() {
        let root = fake_sysfs();
        let cfg = Config::from_toml_str(TEST_CONFIG_TWO_CHANNELS).unwrap();
        let mut e =
            Engine::from_config(&cfg, TEST_CONFIG_TWO_CHANNELS, root.path(), false).unwrap();
        let shared = SharedPaths::new(e.enable_paths());
        e.set_failsafe_paths(shared.clone());
        e.take_control().unwrap();

        // Make the pwm1_enable write fail, then drop pwm1 from the config.
        let pwm1_path = root.path().join("hwmon0/pwm1_enable");
        let mut perms = fs::metadata(&pwm1_path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&pwm1_path, perms).unwrap();

        e.reload(TEST_CONFIG).unwrap();
        assert_eq!(
            read(&root, "pwm1_enable"),
            "1",
            "still stuck in manual mode"
        );
        assert_eq!(
            read(&root, "pwm1"),
            "255",
            "stuck channel is parked at full blast immediately"
        );
        assert!(
            shared.snapshot().contains(&pwm1_path),
            "unrestorable channel must stay on the guard's restore list"
        );

        // The path survives further reloads while the hand-back keeps
        // failing (each reload retries the restore).
        e.reload(TEST_CONFIG).unwrap();
        assert_eq!(read(&root, "pwm1_enable"), "1");
        assert!(shared.snapshot().contains(&pwm1_path));

        // And the failsafe covers the stuck channel like the live ones.
        fs::write(root.path().join("hwmon0/pwm1"), "128\n").unwrap();
        e.failsafe();
        assert_eq!(read(&root, "pwm1"), "255");
    }

    #[test]
    fn reload_retries_handback_of_stuck_channels() {
        let root = fake_sysfs();
        let cfg = Config::from_toml_str(TEST_CONFIG_TWO_CHANNELS).unwrap();
        let mut e =
            Engine::from_config(&cfg, TEST_CONFIG_TWO_CHANNELS, root.path(), false).unwrap();
        let shared = SharedPaths::new(e.enable_paths());
        e.set_failsafe_paths(shared.clone());
        e.take_control().unwrap();

        let pwm1_enable = root.path().join("hwmon0/pwm1_enable");
        fs::set_permissions(&pwm1_enable, fs::Permissions::from_mode(0o444)).unwrap();
        e.reload(TEST_CONFIG).unwrap(); // drops pwm1; hand-back fails

        // Once the write works again, the next reload heals the channel.
        fs::set_permissions(&pwm1_enable, fs::Permissions::from_mode(0o644)).unwrap();
        e.reload(TEST_CONFIG).unwrap();
        assert_eq!(read(&root, "pwm1_enable"), "5", "handed back on retry");
        assert!(e.unrestored.is_empty());
        assert!(!shared.snapshot().contains(&pwm1_enable));
    }

    #[test]
    fn readding_a_stuck_channel_reclaims_it() {
        let root = fake_sysfs();
        let cfg = Config::from_toml_str(TEST_CONFIG_TWO_CHANNELS).unwrap();
        let mut e =
            Engine::from_config(&cfg, TEST_CONFIG_TWO_CHANNELS, root.path(), false).unwrap();
        e.take_control().unwrap();

        let pwm1_enable = root.path().join("hwmon0/pwm1_enable");
        fs::set_permissions(&pwm1_enable, fs::Permissions::from_mode(0o444)).unwrap();
        e.reload(TEST_CONFIG).unwrap(); // drops pwm1; hand-back fails
        assert_eq!(e.unrestored.len(), 1);

        // Re-adding the channel takes it over again — the stale entry must
        // be dropped, and crucially the retry must NOT hand the channel
        // back to firmware right after we reclaimed it.
        fs::set_permissions(&pwm1_enable, fs::Permissions::from_mode(0o644)).unwrap();
        e.reload(TEST_CONFIG_TWO_CHANNELS).unwrap();
        assert_eq!(e.channels.len(), 2);
        assert_eq!(read(&root, "pwm1_enable"), "1", "ours again, still manual");
        assert!(e.unrestored.is_empty(), "stale entry cleaned on re-add");
    }

    #[test]
    fn reload_rejects_hwmon_binding_change() {
        let root = fake_sysfs();
        // A second chip that also exposes a live fan2/pwm2.
        let aux = root.path().join("hwmon2");
        fs::create_dir(&aux).unwrap();
        fs::write(aux.join("name"), "aux\n").unwrap();
        fs::write(aux.join("fan2_input"), "800\n").unwrap();
        fs::write(aux.join("pwm2"), "120\n").unwrap();
        fs::write(aux.join("pwm2_enable"), "5\n").unwrap();

        let mut e = engine(&root);
        e.take_control().unwrap();

        // Same channel name, different chip: refuse — the old header would
        // be stranded in manual mode.
        let moved = TEST_CONFIG.replace(
            "[channels.pwm2]\n        hwmon_name = \"nct6799\"",
            "[channels.pwm2]\n        hwmon_name = \"aux\"",
        );
        let err = e.reload(&moved).unwrap_err();
        assert!(err.to_string().contains("hardware bindings"), "{err:#}");
        assert_eq!(
            e.channels[0].hwmon_name, "nct6799",
            "old config still active"
        );
        assert_eq!(read(&root, "pwm2_enable"), "1", "old header still ours");
        assert_eq!(
            fs::read_to_string(aux.join("pwm2_enable")).unwrap(),
            "5\n",
            "new header untouched"
        );
    }

    /// The timing lives in `fand_core::Spinup` and is unit-tested there;
    /// this proves the engine feeds it the tach and puts the kick on the
    /// hardware instead of the ramp's value.
    #[test]
    fn a_stalled_fan_gets_the_start_pwm_written_to_it() {
        let root = fake_sysfs();
        let cfg_text = TEST_CONFIG.replace(
            "smoothing_seconds = 2",
            "start_pwm = 200\n        smoothing_seconds = 2",
        );
        let cfg = Config::from_toml_str(&cfg_text).unwrap();
        let mut e = Engine::from_config(&cfg, &cfg_text, root.path(), false).unwrap();
        e.take_control().unwrap();
        fs::write(root.path().join("hwmon0").join("fan2_input"), "0\n").unwrap();

        let status = e.tick_once().unwrap();
        assert_eq!(read(&root, "pwm2"), "200", "kicked, not ramped");
        assert_eq!(status.channels["pwm2"].mode, "curve");
        assert_eq!(read(&root, "pwm2_enable"), "1", "still ours");
    }

    /// v1.2: floors hot-apply in both directions. Lowering one used to be
    /// refused outright, which would have rejected calibration's own output.
    #[test]
    fn reload_moves_a_hard_floor_either_way() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        e.take_control().unwrap();

        let stricter = TEST_CONFIG.replace("hard_min_pwm = 60", "hard_min_pwm = 70");
        e.reload(&stricter).expect("raising a floor applies");
        assert_eq!(e.channels[0].min_pwm, 70);

        let looser = TEST_CONFIG
            .replace("hard_min_pwm = 60", "hard_min_pwm = 20")
            .replace("min_pwm = 70", "min_pwm = 25");
        e.reload(&looser).expect("lowering a floor also applies");
        assert_eq!(e.channels[0].min_pwm, 25);
    }

    #[test]
    fn aborted_reload_rolls_back_newly_switched_channels() {
        let root = fake_sysfs();
        // A third header on the nct so the reload adds two channels: pwm1
        // switches fine, pwm3's enable write fails.
        let nct = root.path().join("hwmon0");
        fs::write(nct.join("fan3_input"), "700\n").unwrap();
        fs::write(nct.join("pwm3"), "110\n").unwrap();
        fs::write(nct.join("pwm3_enable"), "5\n").unwrap();
        let pwm3_enable = nct.join("pwm3_enable");
        let mut perms = fs::metadata(&pwm3_enable).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&pwm3_enable, perms).unwrap();

        let mut e = engine(&root);
        let shared = SharedPaths::new(e.enable_paths());
        e.set_failsafe_paths(shared.clone());
        e.take_control().unwrap();

        let three = format!(
            "{TEST_CONFIG_TWO_CHANNELS}
        [channels.pwm3]
        hwmon_name = \"nct6799\"
        curve = \"c\"
        min_pwm = 70
        hard_min_pwm = 60
        smoothing_seconds = 2
    "
        );
        let err = e.reload(&three).unwrap_err();
        assert!(err.to_string().contains("reload aborted"), "{err:#}");
        assert_eq!(e.channels.len(), 1, "old config still active");
        assert_eq!(
            read(&root, "pwm1_enable"),
            "5",
            "pwm1 rolled back to firmware"
        );
        assert!(
            !shared.snapshot().contains(&nct.join("pwm1_enable")),
            "cleanly rolled-back channel leaves the restore list"
        );
    }

    #[test]
    fn reload_keeps_legal_overrides_drops_illegal() {
        let root = fake_sysfs();
        let cfg = Config::from_toml_str(TEST_CONFIG_TWO_CHANNELS).unwrap();
        let mut e =
            Engine::from_config(&cfg, TEST_CONFIG_TWO_CHANNELS, root.path(), false).unwrap();
        e.set_override("pwm1", 200, 60).unwrap();
        e.set_override("pwm2", 75, 60).unwrap();
        // New config raises pwm2's floor above the pinned 75 and drops
        // nothing else.
        let stricter = TEST_CONFIG_TWO_CHANNELS.replace("min_pwm = 70", "min_pwm = 90");
        e.reload(&stricter).unwrap();
        assert!(e.overrides.contains_key("pwm1"), "legal override survives");
        assert!(
            !e.overrides.contains_key("pwm2"),
            "now-illegal override dropped"
        );
    }

    #[test]
    fn reload_from_disk_follows_config_source() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        let cfg_file = root.path().join("config.toml");
        fs::write(
            &cfg_file,
            TEST_CONFIG.replace("[[40, 80], [70, 200]]", "[[40, 90], [70, 210]]"),
        )
        .unwrap();
        e.set_config_source(cfg_file);
        e.reload_from_disk().unwrap();
        e.tick_once().unwrap();
        // New curve target is 146; ramp starts at the firmware pwm 128 and
        // is limited to one max_step_up of 10.
        assert_eq!(read(&root, "pwm2"), "138");
    }

    #[test]
    fn set_config_applies_and_persists_with_backup() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        let cfg_file = root.path().join("config.toml");
        fs::write(&cfg_file, TEST_CONFIG).unwrap();
        e.set_config_source(cfg_file.clone());

        let hotter = TEST_CONFIG.replace("[[40, 80], [70, 200]]", "[[40, 90], [70, 210]]");
        let (result, retick) = e.set_config(&hotter, e.config_version());
        assert!(retick);
        assert_eq!(
            result,
            SetConfigResult::Applied {
                toml: hotter.clone(),
                version: e.config_version(),
                persistence: Persistence::Persisted,
            },
            "applied outcome must carry the exact applied text and version"
        );
        assert_eq!(e.config_generation, 1, "one apply, one generation bump");

        assert_eq!(fs::read_to_string(&cfg_file).unwrap(), hotter);
        let bak = fs::read_to_string(root.path().join("config.toml.bak")).unwrap();
        assert_eq!(bak, TEST_CONFIG, ".bak holds the previous version");
        assert!(!root.path().join("config.toml.tmp").exists());
    }

    /// The CAS matrix: a matching expected version applies; a stale
    /// generation or wrong instance conflicts — and the compare runs
    /// before parsing, so even garbage TOML with a stale version reports
    /// Conflict, proving nothing was touched.
    #[test]
    fn set_config_conflict_touches_nothing() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        let cfg_file = root.path().join("config.toml");
        fs::write(&cfg_file, TEST_CONFIG).unwrap();
        e.set_config_source(cfg_file.clone());
        let current = e.config_version();

        let stale_generation = ConfigVersion {
            generation: current.generation + 1,
            ..current
        };
        let wrong_instance = ConfigVersion {
            instance: current.instance.wrapping_add(1),
            ..current
        };
        for expected in [stale_generation, wrong_instance] {
            let (result, retick) = e.set_config("garbage, never parsed", expected);
            assert_eq!(result, SetConfigResult::Conflict { current });
            assert!(!retick);
            assert_eq!(e.config_toml, TEST_CONFIG, "memory untouched");
            assert_eq!(e.config_version(), current, "generation untouched");
            assert_eq!(
                fs::read_to_string(&cfg_file).unwrap(),
                TEST_CONFIG,
                "disk untouched"
            );
            assert!(!root.path().join("config.toml.bak").exists());
        }
    }

    #[test]
    fn set_config_invalid_never_touches_disk() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        let cfg_file = root.path().join("config.toml");
        fs::write(&cfg_file, TEST_CONFIG).unwrap();
        e.set_config_source(cfg_file.clone());

        let (result, retick) = e.set_config("not toml at all", e.config_version());
        assert!(matches!(result, SetConfigResult::Rejected { .. }));
        assert!(!retick);
        assert_eq!(fs::read_to_string(&cfg_file).unwrap(), TEST_CONFIG);
        assert!(!root.path().join("config.toml.bak").exists());
    }

    #[test]
    fn set_config_dry_run_applies_but_never_persists() {
        let root = fake_sysfs();
        let cfg = Config::from_toml_str(TEST_CONFIG).unwrap();
        let mut e = Engine::from_config(&cfg, TEST_CONFIG, root.path(), true).unwrap();
        let cfg_file = root.path().join("config.toml");
        fs::write(&cfg_file, TEST_CONFIG).unwrap();
        e.set_config_source(cfg_file.clone());

        let hotter = TEST_CONFIG.replace("[[40, 80], [70, 200]]", "[[40, 90], [70, 210]]");
        let (result, _) = e.set_config(&hotter, e.config_version());
        assert!(
            matches!(
                result,
                SetConfigResult::Applied {
                    persistence: Persistence::DryRun,
                    ..
                }
            ),
            "dry-run must be visible in the outcome: {result:?}"
        );
        assert_eq!(e.config_toml, hotter, "applied in memory");
        assert_eq!(
            fs::read_to_string(&cfg_file).unwrap(),
            TEST_CONFIG,
            "file untouched in dry-run"
        );
    }

    /// A persist failure after a successful apply is a successful mutation
    /// with a warning — the running config really did change.
    #[test]
    fn set_config_persist_failure_reports_applied_but_not_persisted() {
        let root = fake_sysfs();
        let mut e = engine(&root);
        // A config path whose directory does not exist: apply succeeds,
        // the persist write cannot.
        e.set_config_source(root.path().join("no-such-dir").join("config.toml"));

        let hotter = TEST_CONFIG.replace("[[40, 80], [70, 200]]", "[[40, 90], [70, 210]]");
        let (result, retick) = e.set_config(&hotter, e.config_version());
        assert!(retick, "the running config did change");
        assert_eq!(e.config_toml, hotter, "applied in memory");
        match result {
            SetConfigResult::AppliedButNotPersisted {
                toml,
                version,
                error,
            } => {
                assert_eq!(toml, hotter);
                assert_eq!(version, e.config_version());
                assert!(error.contains("APPLIED"), "{error}");
                assert!(error.contains("restart will revert"), "{error}");
            }
            other => panic!("expected AppliedButNotPersisted, got {other:?}"),
        }
    }

    #[test]
    fn instance_token_is_nonzero() {
        let root = fake_sysfs();
        let e = engine(&root);
        assert_ne!(e.instance, 0, "zero is reserved for defaulted payloads");
    }

    #[test]
    fn failsafe_drives_full_duty() {
        let root = fake_sysfs();
        let e = engine(&root);
        e.failsafe();
        assert_eq!(read(&root, "pwm2"), "255");
    }

    #[test]
    fn dry_run_never_writes() {
        let root = fake_sysfs();
        let cfg = Config::from_toml_str(TEST_CONFIG).unwrap();
        let mut e = Engine::from_config(&cfg, TEST_CONFIG, root.path(), true).unwrap();
        e.take_control().unwrap();
        e.tick_once().unwrap();
        e.failsafe();
        assert_eq!(read(&root, "pwm2_enable"), "5\n");
        assert_eq!(read(&root, "pwm2"), "128\n");
    }
}
