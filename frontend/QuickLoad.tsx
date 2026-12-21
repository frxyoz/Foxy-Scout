import { useEffect, useId, useRef, useState } from "react";
import "./quickLoad.css";

const STORAGE_KEY = "foxy-quick-load-v1";

function normalizePins(raw: unknown): string[] {
  if (!Array.isArray(raw)) return [];
  if (!raw.every((item): item is string => typeof item === "string")) return [];
  const seen = new Set<string>();
  const result: string[] = [];
  for (const item of raw) {
    const trimmed = item.trim();
    if (!trimmed || seen.has(trimmed)) continue;
    seen.add(trimmed);
    result.push(trimmed);
  }
  return result;
}

function readPins(): string[] {
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    if (raw === null) return [];
    return normalizePins(JSON.parse(raw));
  } catch {
    return [];
  }
}

function writePins(pins: string[]): boolean {
  try {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(pins));
    return true;
  } catch {
    return false;
  }
}

function splitPath(value: string): { fileName: string; directory: string } {
  const sep = value.includes("\\") ? "\\" : "/";
  const parts = value.split(/[\\/]/);
  const fileName = parts.pop() || value;
  const directory = parts.length === 1 && parts[0] === "" ? sep : parts.join(sep);
  return { fileName, directory };
}

export function QuickLoad({
  path,
  busy,
  onLoad,
}: {
  path: string;
  busy: boolean;
  onLoad: (paths: string[]) => void;
}) {
  const [pins, setPins] = useState<string[]>(() => readPins());
  const [expanded, setExpanded] = useState(false);
  const [storageWarning, setStorageWarning] = useState("");
  const panelId = useId();
  const toggleRef = useRef<HTMLButtonElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  const addRef = useRef<HTMLButtonElement>(null);
  const pendingFocusRef = useRef<"remove" | "add-or-toggle" | null>(null);

  const trimmedPath = path.trim();
  const alreadyPinned = !!trimmedPath && pins.includes(trimmedPath);

  useEffect(() => {
    const target = pendingFocusRef.current;
    if (!target) return;
    pendingFocusRef.current = null;
    if (target === "remove") {
      const firstRemove =
        panelRef.current?.querySelector<HTMLButtonElement>(".quick-load-remove");
      if (firstRemove) {
        firstRemove.focus();
        return;
      }
    }
    if (addRef.current && !addRef.current.disabled) {
      addRef.current.focus();
    } else {
      toggleRef.current?.focus();
    }
  }, [pins]);

  function updatePins(next: string[]) {
    setPins(next);
    if (writePins(next)) setStorageWarning("");
    else
      setStorageWarning(
        "Could not save linked files in browser storage. Changes apply for this session only.",
      );
  }

  function addPin() {
    if (!trimmedPath || busy || pins.includes(trimmedPath)) return;
    updatePins([...pins, trimmedPath]);
  }

  function removePin(target: string) {
    if (busy) return;
    pendingFocusRef.current = "remove";
    updatePins(pins.filter((item) => item !== target));
  }

  function clearPins() {
    if (busy || pins.length === 0) return;
    pendingFocusRef.current = "add-or-toggle";
    updatePins([]);
  }

  useEffect(() => {
    if (!expanded) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      if (
        panelRef.current?.contains(event.target as Node) ||
        event.target === toggleRef.current
      ) {
        event.preventDefault();
        event.stopPropagation();
        setExpanded(false);
        toggleRef.current?.focus();
      }
    };
    document.addEventListener("keydown", onKeyDown, true);
    return () => document.removeEventListener("keydown", onKeyDown, true);
  }, [expanded]);

  return (
    <section className="quick-load" aria-label="Quick Load">
      <div className="quick-load-bar">
        <button
          type="button"
          className="quick-load-action"
          disabled={busy || pins.length === 0}
          aria-busy={busy || undefined}
          onClick={() => {
            if (!busy && pins.length > 0) onLoad(pins);
          }}
        >
          {busy ? "Quick loading…" : "Quick Load"}
        </button>
        <button
          ref={toggleRef}
          type="button"
          className="quick-load-toggle"
          aria-expanded={expanded}
          aria-controls={panelId}
          onClick={() => setExpanded((open) => !open)}
        >
          {`Linked (${pins.length})`}
        </button>
      </div>
      {!expanded && pins.length === 0 && (
        <p className="filter-hint quick-load-empty">
          No saves linked yet. Link saves from the same career to enable Quick Load.
        </p>
      )}
      {expanded && (
        <div
          id={panelId}
          ref={panelRef}
          className="quick-load-panel"
          role="region"
          aria-label="Linked career saves"
        >
          <p className="filter-hint quick-load-note">
            Link only saves from the same career. Quick Load reads the newest stable saved file and does not include unsaved FM progress.
          </p>
          <button
            ref={addRef}
            type="button"
            className="quick-load-add"
            disabled={busy || !trimmedPath || alreadyPinned}
            onClick={addPin}
          >
            Link current save
          </button>
          {!trimmedPath && (
            <p className="filter-hint quick-load-note">
              Select a .fm save above to link it.
            </p>
          )}
          {alreadyPinned && (
            <p className="filter-hint quick-load-note">
              Selected save is already linked.
            </p>
          )}
          {storageWarning && (
            <p className="filter-hint quick-load-warning" role="status">
              {storageWarning}
            </p>
          )}
          {pins.length === 0 ? (
            <p className="filter-hint quick-load-note">
              No saves linked yet. Recent saves are never linked automatically.
            </p>
          ) : (
            <>
              <ul className="quick-load-list" aria-label="Linked save files">
                {pins.map((item) => {
                  const { fileName, directory } = splitPath(item);
                  return (
                    <li key={item} className="quick-load-item">
                      <div className="quick-load-path" title={item}>
                        <span className="quick-load-name">{fileName}</span>
                        {directory && (
                          <span className="quick-load-dir">{directory}</span>
                        )}
                      </div>
                      <button
                        type="button"
                        className="quick-load-remove"
                        disabled={busy}
                        aria-label={`Remove ${item}`}
                        title={`Remove ${item}`}
                        onClick={() => removePin(item)}
                      >
                        ×
                      </button>
                    </li>
                  );
                })}
              </ul>
              <button
                type="button"
                className="text-button quick-load-clear"
                disabled={busy}
                onClick={clearPins}
              >
                Clear linked saves
              </button>
            </>
          )}
        </div>
      )}
    </section>
  );
}
