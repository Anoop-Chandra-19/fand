# fand — fan control daemon + CLI + GUI for Linux

Full spec: `docs/PLAN.md` (hardware facts there were verified by hand on the
target machine — treat as ground truth). Cargo workspace: `fand-core` (pure
logic, no I/O), `fand-proto` (socket types), `fand` (root daemon), `fanctl`
(CLI), `gui/` (Tauri 2, phase 6).

## Safety invariants — enforce in every change and review

This daemon writes to real fan hardware as root. Non-negotiable:

- No PWM write outside 0–255; never write to a channel that is not both
  configured and probed-live (`fanN_input > 0` under firmware control).
- Every exit path — clean, signal, panic, SIGKILL-via-ExecStopPost — must end
  with `pwm*_enable = 5` (firmware auto; verified restore value on NCT6799).
- Sensor failure (read error, temp ≤ 0 °C, temp ≥ 115 °C) ⇒ write 255 to all
  controlled PWMs ⇒ restore auto ⇒ exit nonzero. Never loop on stale data.
- A sysfs read/write that fails with EBUSY ("Device or resource busy") is
  retried a few times (~0.3 s total, `hwmon::retry_if_busy`) before it
  counts as a failure: other programs share the fan chip.
  Only EBUSY is retried; every other error still goes straight to failsafe.
- **The floor is the operator's, not ours.** `DEFAULT_HARD_MIN_PWM` (60) is
  what a channel gets when it declares no `hard_min_pwm`; it is a default,
  never a bound. A declared floor may be anything down to 0, which lets the
  fan stop. Do not add rails that reject a value the operator chose, and do
  not reintroduce the old bound without asking.
- **Channels declare their own hardware — no policy is keyed off a channel
  name.** A channel may declare `hard_min_pwm`, `start_pwm`, `steady_only`
  (bans trigger curves and calibration sweeps) and a `label`. The only floor
  rule left in `Config::validate` is `min_pwm >= hard_min_pwm`, which catches
  a typo in the operator's own two numbers. Floors hot-apply in both
  directions.
- A channel that can stop needs `start_pwm`: `fand_core::Spinup` writes it
  straight past the ramp when the tach reads 0, escalates to 255 once after
  `SPINUP_PATIENCE`, then faults the channel back to firmware auto and
  reports `mode = "faulted"` until a reload re-arms it.
- On this machine that means **pwm1 declares `hard_min_pwm = 80` and
  `steady_only = true`**: the AIO pump rides that header inline (Arctic
  Liquid Freezer II 360: pump + VRM fan + 3 rad fans, pump has no tach), and
  80 (~31% duty) is at/above the firmware-auto idle of 77/255 this system
  has proven safe. Never propose lowering it.
- Resolve hwmon devices by `name` file at every start ("nct6799", "k10temp");
  indices are not stable across boots.
- Never control GPU fans — the GPU is a temperature input only (via NVML).
- Mixes combine member curve *outputs* (each curve evaluated at its own
  sensor), never one curve fed a combined temperature. `max` is the default
  and the safety-documented choice; `min`/`average` are explicit opt-ins
  (phase-7 decision) that clients must always display — a min-mix can
  under-cool the hotter component.

## Workflow

- `fand-core` stays pure (no I/O) and heavily unit-tested; all sysfs/NVML
  access lives in the `fand` crate.
- Manual hardware tests: pwm2 (case) first, pwm1 (CPU radiator) after.
- Build order is phased (plan §9); each phase should be shippable. Phases
  start on the user's explicit go-ahead, not automatically.
- The user manages git himself — never commit or push unless asked.
- The user is learning Rust with this project: explain concepts in chat
  when walking through new code; code comments only for genuinely subtle
  logic, never for teaching syntax.
- User's shell is fish — write any user-facing snippets/docs accordingly.

## Deployed service (since 2026-07-02)

fand is installed system-wide and enabled: `fand.service` controls the real
fans at boot from `/usr/local/bin/fand` (a snapshot — NOT the repo build),
config at `/etc/fand/config.toml`.

- Never run a repo-built daemon against real hardware while the service is
  up; `sudo systemctl stop fand` first (its ExecStopPost restores firmware
  auto). Develop unprivileged instead:
  `fand --dry-run --socket /tmp/... ` + `fanctl --socket /tmp/...`.
- Shipping a change: `cargo build --release && sudo scripts/install.sh &&
  sudo systemctl restart fand` (the user runs privileged commands himself).
- **The 2026-07-04 deployment freeze ENDED at the 2026-08-15 cutover.** The
  service now runs the full post-redesign build (phases 7–10) with
  new-schema config, so repo-built `fanctl`/GUI finally match the live
  daemon and may be pointed at the real socket. Rollback pair kept at
  `/usr/local/bin/{fand,fanctl}.snapshot-20260703` +
  `/etc/fand/config.toml.old-schema`. Normal shipping cadence resumes.
- The GUI installs system-wide too (`fand-gui` + desktop entry + icons), but
  only if built first: `cd gui && npx tauri build`. install.sh skips it
  cleanly otherwise. AppImage bundling needs `NO_STRIP=1` on this distro —
  see REDESIGN.md for why.
- Emergency hand-back at any time: `sudo fand --restore-auto`.
- Health checkup: `systemctl status fand` (uptime/restarts/memory trend),
  `journalctl -u fand` (grep FAILSAFE / implausible / restore),
  `sg fand -c "fanctl status"`.
