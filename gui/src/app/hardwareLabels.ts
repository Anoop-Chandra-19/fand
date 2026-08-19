import type { ChannelSettings } from "../api/daemonTypes";

// Friendly names for this machine's hardware; unknown names fall back to
// the raw identifier — which always stays visible next to the label.
// Channels carry their own label in config; these are only the fallback for
// ones that declare none.
const CHANNEL_LABELS: Record<string, string> = {
  pwm1: "CPU radiator · AIO pump",
  pwm2: "Case fans",
};

export function channelLabel(
  name: string,
  settings?: Pick<ChannelSettings, "label">,
): string | undefined {
  return settings?.label ?? CHANNEL_LABELS[name];
}

export const SENSOR_LABELS: Record<string, string> = {
  cpu: "CPU · Core (Tctl) · Ryzen 7 7800X3D",
  gpu: "GPU · NVIDIA GeForce RTX 4090",
};
