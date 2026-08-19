import { invoke } from "@tauri-apps/api/core";

export function getDaemonSocket(): Promise<string> {
  return invoke<string>("daemon_socket");
}

export async function reloadDaemonConfig(): Promise<void> {
  await invoke("reload_config");
}

/** One hwmon device as the backend's read-only sysfs scan found it. */
export interface DetectedChip {
  name: string;
  dir: string;
  fans: { index: number; rpm: number | null }[];
  pwms: number[];
  temps: { index: number; label: string | null; celsius: number | null }[];
}

/**
 * What this machine physically has, independent of what the config names.
 * Reads sysfs directly, so it works with no daemon running.
 */
export function detectHardware(): Promise<DetectedChip[]> {
  return invoke<DetectedChip[]>("detect_hardware");
}
