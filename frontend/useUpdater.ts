import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen, UnlistenFn } from "@tauri-apps/api/event";

export type UpdateStatus =
  | "idle"
  | "checking"
  | "current"
  | "available"
  | "installing"
  | "error"
  | "unsupported";

export interface UpdateInfo {
  version: string;
  supported: boolean;
}

export interface UpdateNotice {
  version: string;
}

export interface UpdateProgress {
  downloaded: number;
  total: number | null;
}

export interface UpdaterState {
  ready: boolean;
  currentVersion: string | null;
  supported: boolean;
  status: UpdateStatus;
  availableVersion: string | null;
  progress: UpdateProgress | null;
  error: string | null;
  noticeDismissed: boolean;
  check: () => Promise<void>;
  install: () => Promise<void>;
  dismissNotice: () => void;
  retry: () => Promise<void>;
}

function hasTauriBridge(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

function canListenEvents(): boolean {
  if (!hasTauriBridge()) return false;
  const internals = (window as { __TAURI_INTERNALS__?: { transformCallback?: unknown } }).__TAURI_INTERNALS__;
  return typeof internals?.transformCallback === "function";
}

function isValidUpdateInfo(value: unknown): value is UpdateInfo {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as UpdateInfo).version === "string" &&
    typeof (value as UpdateInfo).supported === "boolean"
  );
}

function isValidUpdateNotice(value: unknown): value is UpdateNotice {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as UpdateNotice).version === "string" &&
    (value as UpdateNotice).version.length > 0
  );
}

function isValidProgress(value: unknown): value is UpdateProgress {
  if (typeof value !== "object" || value === null) return false;
  const { downloaded, total } = value as { downloaded: unknown; total: unknown };
  if (typeof downloaded !== "number" || !Number.isFinite(downloaded) || downloaded < 0) return false;
  if (total !== null && (typeof total !== "number" || !Number.isFinite(total) || total < 0)) return false;
  return true;
}

function formatError(error: unknown): string {
  if (typeof error === "string" && error.trim()) return error;
  if (error instanceof Error && error.message.trim()) return error.message;
  return "An unexpected update error occurred. Please try again.";
}

export function useUpdater(): UpdaterState {
  const [ready, setReady] = useState(false);
  const [currentVersion, setCurrentVersion] = useState<string | null>(null);
  const [supported, setSupported] = useState(false);
  const [status, setStatus] = useState<UpdateStatus>("idle");
  const [availableVersion, setAvailableVersion] = useState<string | null>(null);
  const [progress, setProgress] = useState<UpdateProgress | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [noticeDismissed, setNoticeDismissed] = useState(false);

  const mountedRef = useRef(true);
  const supportedRef = useRef(false);
  const inFlightRef = useRef(false);
  const installingRef = useRef(false);
  const availableVersionRef = useRef<string | null>(null);
  const startupDoneRef = useRef(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const runCheck = useCallback(async () => {
    if (!hasTauriBridge() || !supportedRef.current || inFlightRef.current) return;
    inFlightRef.current = true;
    installingRef.current = false;
    if (mountedRef.current) {
      setStatus("checking");
      setError(null);
      setProgress(null);
    }
    try {
      const notice = await invoke<UpdateNotice | null>("check_update");
      if (!mountedRef.current) return;
      if (notice === null || notice === undefined) {
        availableVersionRef.current = null;
        setAvailableVersion(null);
        setStatus("current");
      } else if (isValidUpdateNotice(notice)) {
        availableVersionRef.current = notice.version;
        setAvailableVersion(notice.version);
        setStatus("available");
      } else {
        availableVersionRef.current = null;
        setAvailableVersion(null);
        setStatus("error");
        setError("Received an invalid update response.");
      }
    } catch (err) {
      if (!mountedRef.current) return;
      availableVersionRef.current = null;
      setAvailableVersion(null);
      setStatus("error");
      setError(formatError(err));
    } finally {
      inFlightRef.current = false;
    }
  }, []);

  const install = useCallback(async () => {
    const targetVersion = availableVersionRef.current;
    if (!hasTauriBridge() || !supportedRef.current || !targetVersion || inFlightRef.current) return;
    inFlightRef.current = true;
    installingRef.current = true;
    if (mountedRef.current) {
      setStatus("installing");
      setError(null);
      setProgress({ downloaded: 0, total: null });
    }
    try {
      await invoke<void>("install_update", { version: targetVersion });
      // Native handles restart on macOS/Linux and installer relaunch on Windows.
      if (mountedRef.current) {
        installingRef.current = false;
      }
    } catch (err) {
      installingRef.current = false;
      availableVersionRef.current = null;
      if (mountedRef.current) {
        setAvailableVersion(null);
        setProgress(null);
        setStatus("error");
        setError(formatError(err));
      }
    } finally {
      inFlightRef.current = false;
    }
  }, []);

  const dismissNotice = useCallback(() => {
    setNoticeDismissed(true);
  }, []);

  const retry = useCallback(async () => {
    await runCheck();
  }, [runCheck]);

  useEffect(() => {
    if (!hasTauriBridge() || startupDoneRef.current) return;
    startupDoneRef.current = true;
    let active = true;

    (async () => {
      try {
        const info = await invoke<UpdateInfo>("update_info");
        if (!active || !mountedRef.current || !isValidUpdateInfo(info)) return;
        supportedRef.current = info.supported;
        setCurrentVersion(info.version);
        setSupported(info.supported);
        setReady(true);
        if (!info.supported) {
          setStatus("unsupported");
          return;
        }
        await runCheck();
      } catch {
        // Tolerate absent updater command in browser preview or older test mocks.
      }
    })();

    return () => {
      active = false;
    };
  }, [runCheck]);

  useEffect(() => {
    if (!ready || !supported || !canListenEvents()) return;
    let disposed = false;
    let unlisten: UnlistenFn | null = null;

    (async () => {
      try {
        const stop = await listen<UpdateProgress>("update-progress", (event) => {
          if (disposed || !mountedRef.current || !installingRef.current) return;
          if (!isValidProgress(event.payload)) return;
          setProgress({ downloaded: event.payload.downloaded, total: event.payload.total });
        });
        if (disposed) {
          stop();
        } else {
          unlisten = stop;
        }
      } catch {
        // Ignore missing event listener internals in mocked environments.
      }
    })();

    return () => {
      disposed = true;
      if (unlisten) {
        unlisten();
        unlisten = null;
      }
    };
  }, [ready, supported]);

  return {
    ready,
    currentVersion,
    supported,
    status,
    availableVersion,
    progress,
    error,
    noticeDismissed,
    check: runCheck,
    install,
    dismissNotice,
    retry,
  };
}
