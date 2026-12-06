import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

// The Release Channel this Desktop follows (D16): "stable" follows releases, "dev" also gets
// every development build. The backend stores it and applies it at once.
export type ReleaseChannel = "stable" | "dev";

const isChannel = (v: unknown): v is ReleaseChannel => v === "stable" || v === "dev";

export const channelErrorText = (e: unknown): string =>
  typeof e === "string" ? e : (e as { message?: string } | null)?.message ?? String(e);

/// `channel` is null until read, and stays null when the backend has no such command (an older
/// one): the selector is then hidden. A failed change returns to the stored value and sets `error`.
export function useReleaseChannel(): { channel: ReleaseChannel | null; busy: boolean; error: string | null; set: (c: ReleaseChannel) => Promise<void> } {
  const [channel, setChannel] = useState<ReleaseChannel | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    invoke<string>("hosts_release_channel")
      .then(c => { if (mounted.current && isChannel(c)) setChannel(c); })
      .catch(() => {});
    return () => { mounted.current = false; };
  }, []);
  const set = useCallback(async (next: ReleaseChannel) => {
    setError(null);
    setBusy(true);
    try {
      await invoke("hosts_set_release_channel", { channel: next });
      if (mounted.current) setChannel(next);
    } catch (e) {
      if (mounted.current) setError(channelErrorText(e));
    } finally {
      if (mounted.current) setBusy(false);
    }
  }, []);
  return { channel, busy, error, set };
}
