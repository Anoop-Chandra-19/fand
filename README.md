# fand

Fan control for Linux, in the spirit of FanControl on Windows: you draw
temperature-to-speed curves, and a small background daemon keeps your fans
following them.

A single privileged daemon does all the talking to the hardware — reading
temperatures, writing fan speeds, and handing control back to the firmware
if anything goes wrong. Everything else is a client: `fanctl` on the command
line, and a desktop GUI for editing curves by dragging points around.

Curves are per-sensor: a CPU curve watches the CPU, a GPU curve watches the
GPU. A *mix* curve combines several curves and, by default, takes whichever
is asking for the most airflow — so a hot GPU still spins the case fans up
even when the CPU is idle.

Your fans never stop. Every channel declares the minimum speed its hardware
needs — a header with a water pump wired inline needs a higher floor than one
driving case fans — and the daemon refuses configs that try to undercut it,
or to weaken a floor while it's running.

> **Only tested on one motherboard.** fand is developed against an ASRock
> B650E Taichi (NCT6799D sensor chip, Ryzen CPU, NVIDIA GPU). Nothing in the
> daemon is specific to that board any more — sensors, channels and their
> safety floors all come from the config file — but no other hardware has
> been tried, and the shipped example config describes this machine. Read it
> and rewrite it for yours before enabling the service.

## Install

```fish
cargo build --release
sudo scripts/install.sh
sudo systemctl enable --now fand
```

The install script drops `fand` and `fanctl` in /usr/local/bin, sets up the
systemd service, and writes a starter config to `/etc/fand/config.toml` if
you don't already have one — it will never overwrite a config you've edited.
It also creates a `fand` group and adds you to it, so log out and back in
before using `fanctl`.

Enabling the service is a separate step on purpose: look over the config and
try things out first.

To uninstall (your config is left alone):

```fish
sudo scripts/install.sh uninstall
```

## Using it

```fish
fanctl status        # temperatures, fan RPMs and speeds right now
fanctl watch         # the same, live
```

Editing curves is easiest in the GUI, but `fanctl` can do it too:

```fish
fanctl curve show
fanctl curve set cpu 40:80 60:55% 80:100%
```

Each `40:80` pair means "at 40 °C, run at 80" — speeds are 0–255, or a
percentage if you'd rather.

To pin a fan temporarily, say while you're chasing down a noise:

```fish
fanctl override pwm2 55% --ttl 120     # 55% for two minutes, then back to normal
fanctl override pwm2 --clear
```

The daemon still enforces that channel's minimum, and overrides expire on
their own so you can't accidentally leave a fan pinned.

For everything else there's the config file:

```fish
fanctl config show     # what the daemon is running right now
fanctl config edit     # open it in $EDITOR, checked and applied when you save
```

`config edit` validates before anything is applied, so a typo gets rejected
instead of leaving you with no fan control.

## If something goes wrong

Hand the fans back to your motherboard firmware immediately:

```fish
sudo fand --restore-auto
```

The daemon does this by itself on every exit path — clean shutdown, crash,
even a hard kill. If sensors start reporting nonsense, it slams every fan it
controls to full speed, restores firmware control, and quits rather than
running on stale readings.

Logs are in the journal:

```fish
systemctl status fand
journalctl -u fand
```

## Development

```fish
just sync               # fetch all deps — run this first, safe to re-run
just ci-all             # fmt, checks, tests, clippy, GUI frontend
just                    # list every recipe
```

`just ci` is the Rust-only subset if you don't want to wait on the frontend.

Don't point a freshly built daemon at real hardware while the service is
running — stop it first with `sudo systemctl stop fand`. For day-to-day work
there are two sandboxes that touch nothing:

```fish
just dev                # GUI plus a dry-run daemon: real sensors, no writes
just dev-mock           # GUI plus a fake daemon with made-up data
just dev-mock heat-ramp # also: normal, flappy, restart
```

Or by hand:

```fish
cargo run -p fand -- --dry-run --socket /tmp/fand-dev.sock
cargo run -p fanctl -- --socket /tmp/fand-dev.sock status
```
