import { useEffect, useState, type ReactNode } from "react";
import { CloseButton, Dialog } from "../../adw/Dialog";
import { ActionRow, BoxedList, ComboRow, SpinRow } from "../../adw/rows";
import { detectHardware, type DetectedChip } from "../../api/daemonCommands";
import type { ChannelSettings } from "../../api/daemonTypes";
import { dutyPercent } from "../../features/pwm";
import { ACCENTS, type Accent } from "./accent";

function PrefGroup({
  title,
  description,
  children,
}: {
  title: string;
  description?: string;
  children?: ReactNode;
}) {
  return (
    <section className="flex flex-col gap-2">
      <div className="px-1">
        <h2 className="m-0 font-bold">{title}</h2>
        {description && (
          <p className="mb-0 mt-0.5 text-[0.82rem] leading-[1.4] text-dim">{description}</p>
        )}
      </div>
      {children}
    </section>
  );
}

const dimValue = "text-[0.82rem] text-dim";

/** "2 controllable headers · 13 temperatures", or what's missing. */
function describeChip(chip: DetectedChip): string {
  const controllable = chip.fans.filter(
    (f) => f.rpm !== null && f.rpm > 0 && chip.pwms.includes(f.index),
  ).length;
  const parts = [
    controllable > 0
      ? `${controllable} controllable header${controllable === 1 ? "" : "s"}`
      : chip.pwms.length > 0
        ? "pwm outputs, but no header reporting a speed"
        : "no fan control",
  ];
  if (chip.temps.length > 0) {
    parts.push(`${chip.temps.length} temperature${chip.temps.length === 1 ? "" : "s"}`);
  }
  return parts.join(" · ");
}

/**
 * App-level preferences. Daemon behavior is tuned in the per-channel and
 * per-curve dialogs; the failsafe limits are invariants and are shown
 * here read-only so the dialog documents what the daemon enforces.
 */
export function PreferencesDialog({
  accent,
  onAccent,
  chartMinutes,
  onChartMinutes,
  socketPath,
  connected,
  channelSettings,
  onReloadConfig,
  onClose,
}: {
  accent: Accent;
  onAccent: (accent: Accent) => void;
  chartMinutes: number;
  onChartMinutes: (minutes: number) => void;
  socketPath: string | null;
  connected: boolean | null;
  channelSettings: Record<string, ChannelSettings>;
  onReloadConfig: () => Promise<string | null>;
  onClose: () => void;
}) {
  const floors = Object.entries(channelSettings)
    .map(([name, s]) => `${name} ${s.hard_min_pwm}`)
    .join(" · ");
  const [reloadError, setReloadError] = useState<string | null>(null);
  // Scanned once when the dialog opens: hwmon topology does not change
  // while the machine is running.
  const [chips, setChips] = useState<DetectedChip[] | null>(null);
  const [detectError, setDetectError] = useState<string | null>(null);
  useEffect(() => {
    void detectHardware().then(setChips, (e: unknown) => {
      setChips([]);
      setDetectError(String(e));
    });
  }, []);
  return (
    <Dialog width={560} label="Preferences" onClose={onClose}>
      <div className="flex shrink-0 items-center justify-between gap-2 border-b border-separator py-2.5 pl-4 pr-3">
        <div className="font-bold">Preferences</div>
        <CloseButton onClose={onClose} />
      </div>
      <div className="flex flex-col gap-5.5 overflow-auto px-5.5 pb-6.5 pt-5">
        <PrefGroup
          title="Appearance"
          description="fand is dark-only, matching its libadwaita styling. Accent tints suggested buttons, switches and curve lines. The cpu/gpu chart series and the warning marker keep their fixed colors."
        >
          <BoxedList>
            <ComboRow
              title="Accent color"
              value={accent}
              options={[...ACCENTS]}
              onChange={(v) => onAccent(v as Accent)}
            />
          </BoxedList>
        </PrefGroup>

        <PrefGroup
          title="Overview"
          description="How much history the Temperatures chart and the per-fan sparklines keep."
        >
          <BoxedList>
            <SpinRow
              title="Chart history"
              value={chartMinutes}
              min={5}
              max={30}
              step={5}
              unit="min"
              onChange={onChartMinutes}
            />
          </BoxedList>
        </PrefGroup>

        <PrefGroup
          title="Daemon"
          description="fand runs as a system service; this window is just a client on its socket."
        >
          <BoxedList>
            <ActionRow
              title="Connection"
              trailing={
                <span
                  className={`numeric text-[0.82rem] ${connected ? "text-success" : "text-error"}`}
                >
                  {connected ? "connected" : "unreachable"}
                </span>
              }
            />
            <ActionRow
              title="Socket"
              trailing={<span className="numeric text-[0.82rem] text-dim">{socketPath ?? "—"}</span>}
            />
            <ActionRow
              title="Reload config from disk"
              subtitle="re-read the daemon's config file and hot-apply it"
              activatable
              onClick={() => {
                void onReloadConfig().then(setReloadError);
              }}
              trailing={
                <span className="text-[0.82rem] font-bold text-accent">Reload</span>
              }
            />
          </BoxedList>
          {reloadError && (
            <div className="px-1 text-[0.82rem] leading-[1.4] text-error">{reloadError}</div>
          )}
        </PrefGroup>

        <PrefGroup
          title="Detected hardware"
          description="What this machine exposes through hwmon, read straight from sysfs — not what the config names. A header with no tachometer reading cannot be controlled."
        >
          <BoxedList>
            {chips === null ? (
              <ActionRow title="Scanning…" />
            ) : chips.length === 0 ? (
              <ActionRow title="No hwmon devices found" />
            ) : (
              chips.map((chip) => (
                <ActionRow
                  key={chip.dir}
                  title={chip.name}
                  subtitle={describeChip(chip)}
                  trailing={
                    <span className={`numeric ${dimValue}`}>{chip.dir.split("/").pop()}</span>
                  }
                />
              ))
            )}
          </BoxedList>
          {detectError && (
            <div className="px-1 text-[0.82rem] leading-[1.4] text-error">{detectError}</div>
          )}
        </PrefGroup>

        <PrefGroup
          title="Safety"
          description="The daemon owns the thermal failsafe. These are invariants, not settings: they cannot be disabled or tuned from any client."
        >
          <BoxedList>
            <ActionRow
              title="Failsafe temperature"
              subtitle="sensor failure, ≤ 0 °C or ≥ this → every fan to 100 %, then firmware auto"
              trailing={<span className={`numeric ${dimValue}`}>115 °C</span>}
            />
            <ActionRow
              title="Min PWM floors"
              subtitle={`fans never stop; each channel declares the floor its hardware needs, never below ${dutyPercent(60)} % duty`}
              trailing={<span className={`numeric ${dimValue}`}>{floors || "—"}</span>}
            />
            <ActionRow
              title="On exit"
              subtitle="every exit path hands the fans back to the BIOS"
              trailing={<span className={dimValue}>firmware auto</span>}
            />
          </BoxedList>
        </PrefGroup>
      </div>
    </Dialog>
  );
}
