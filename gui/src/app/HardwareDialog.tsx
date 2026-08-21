import { useEffect, useState, type ReactNode } from "react";
import { CloseButton, Dialog } from "../adw/Dialog";
import { ActionRow, BoxedList } from "../adw/rows";
import { detectHardware, type DetectedChip } from "../api/daemonCommands";
import type { ChannelSettings } from "../api/daemonTypes";
import { dutyPercent } from "../features/pwm";
import { channelLabel } from "./hardwareLabels";

const dimValue = "text-[0.82rem] text-dim";

function Group({
  title,
  description,
  children,
}: {
  title: string;
  description: string;
  children: ReactNode;
}) {
  return (
    <section className="flex flex-col gap-2">
      <div className="px-1">
        <h2 className="m-0 font-bold">{title}</h2>
        <p className="mb-0 mt-0.5 text-[0.82rem] leading-[1.4] text-dim">{description}</p>
      </div>
      {children}
    </section>
  );
}

/** A header is controllable only if it has both a pwm output and a live tach. */
function controllableFans(chip: DetectedChip) {
  return chip.fans.filter((f) => f.rpm !== null && f.rpm > 0 && chip.pwms.includes(f.index));
}

/** "2 controllable headers · 13 temperatures", or what's missing. */
function describeChip(chip: DetectedChip): string {
  const controllable = controllableFans(chip).length;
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
 * What this machine has and what the daemon will never do to it — all
 * read-only. Nothing here is a setting: the failsafe is an invariant, the
 * per-channel floors are declared in the daemon's config file, and the chip
 * list comes straight from a sysfs scan.
 */
export function HardwareDialog({
  channelSettings,
  onClose,
}: {
  channelSettings: Record<string, ChannelSettings>;
  onClose: () => void;
}) {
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

  const channels = Object.entries(channelSettings);

  return (
    <Dialog width={560} label="Hardware and safety" onClose={onClose}>
      <div className="flex shrink-0 items-center justify-between gap-2 border-b border-separator py-2.5 pl-4 pr-3">
        <div className="font-bold">Hardware &amp; safety</div>
        <CloseButton onClose={onClose} />
      </div>
      <div className="flex flex-col gap-5.5 overflow-auto px-5.5 pb-6.5 pt-5">
        <Group
          title="Detected hardware"
          description="What this machine exposes through hwmon, read straight from sysfs — not what the config names. A header with no tachometer reading cannot be controlled."
        >
          <BoxedList>
            {chips === null ? (
              <ActionRow title="Scanning…" />
            ) : chips.length === 0 ? (
              <ActionRow title="No hwmon devices found" />
            ) : (
              chips.map((chip) => {
                const live = controllableFans(chip);
                return (
                  <ActionRow
                    key={chip.dir}
                    title={chip.name}
                    subtitle={
                      <>
                        {describeChip(chip)}
                        {live.length > 0 && (
                          <span className="numeric block">
                            {live.map((f) => `pwm${f.index} ${f.rpm} rpm`).join(" · ")}
                          </span>
                        )}
                      </>
                    }
                    trailing={
                      <span className={`numeric ${dimValue}`}>{chip.dir.split("/").pop()}</span>
                    }
                  />
                );
              })
            )}
          </BoxedList>
          {detectError && (
            <div className="px-1 text-[0.82rem] leading-[1.4] text-error">{detectError}</div>
          )}
        </Group>

        <Group
          title="Controlled headers"
          description="Each channel declares in the daemon's config what its hardware needs. Min PWM can be moved from this app but never below the declared floor; the floor itself is a config file edit, and applies on reload."
        >
          <BoxedList>
            {channels.length === 0 ? (
              <ActionRow title="No channels configured" />
            ) : (
              channels.map(([name, s]) => (
                <ActionRow
                  key={name}
                  title={<span className="font-mono">{name}</span>}
                  subtitle={
                    <>
                      {channelLabel(name, s) ?? "unlabelled"}
                      {s.steady_only && (
                        <span className="block">
                          steady control only · trigger curves and sweeps refused
                        </span>
                      )}
                      {s.hard_min_pwm === 0 && (
                        <span className="block">
                          may stop · restarts at pwm {s.start_pwm}
                        </span>
                      )}
                    </>
                  }
                  trailing={
                    <span className={`numeric ${dimValue}`}>
                      {s.hard_min_pwm === 0
                        ? "no floor"
                        : `floor ${s.hard_min_pwm} · ${dutyPercent(s.hard_min_pwm)} %`}
                    </span>
                  }
                />
              ))
            )}
          </BoxedList>
        </Group>

        <Group
          title="Failsafe"
          description="The daemon owns the thermal failsafe. These are invariants, not settings: they cannot be disabled or tuned from any client."
        >
          <BoxedList>
            <ActionRow
              title="Failsafe temperature"
              subtitle="sensor failure, ≤ 0 °C or ≥ this → every fan to 100 %, then firmware auto"
              trailing={<span className={`numeric ${dimValue}`}>115 °C</span>}
            />
            <ActionRow
              title="Stopped fans are restarted"
              subtitle="a fan reading 0 rpm when it should be turning is forced to its start PWM, then to full; a fan that still will not turn goes back to the BIOS"
              trailing={<span className={dimValue}>automatic</span>}
            />
            <ActionRow
              title="On exit"
              subtitle="every exit path hands the fans back to the BIOS"
              trailing={<span className={dimValue}>firmware auto</span>}
            />
          </BoxedList>
        </Group>
      </div>
    </Dialog>
  );
}
