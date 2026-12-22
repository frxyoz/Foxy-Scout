import { ReactNode, useEffect, useRef, useState } from "react";
import { useUpdater } from "./useUpdater";
import "./header.css";

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function Icon({ name }: { name: "settings" | "about" | "more" | "quit" | "close" }) {
  return <svg aria-hidden="true" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round">
    {name === "settings" ? <><path d="m9.5 3-.7 2.2-2 .9-2.1-.5-2.5 4.3 1.5 1.7v2.3l-1.5 1.6 2.5 4.3 2.2-.5 1.9 1 .7 2.1h5l.7-2.2 2-.9 2.1.5 2.5-4.3-1.5-1.7v-2.3l1.5-1.6-2.5-4.3-2.2.5-1.9-1L14.5 3z"/><circle cx="12" cy="12.5" r="3"/></>
      : name === "about" ? <><circle cx="12" cy="12" r="9"/><path d="M12 11v6m0-10h.01"/></>
      : name === "quit" ? <><path d="M10 4H4v16h6m5-12 4 4-4 4m-7-4h11"/></>
      : name === "close" ? <path d="m6 6 12 12M6 18 18 6"/>
      : <><circle cx="5" cy="12" r="1.25"/><circle cx="12" cy="12" r="1.25"/><circle cx="19" cy="12" r="1.25"/></>}
  </svg>;
}
export function AppHeader({ settings, onAbout, onQuit }: { settings: ReactNode; onAbout: () => void; onQuit: () => void }) {
  const updater = useUpdater();
  const [panel, setPanel] = useState<"settings" | "menu" | null>(null);
  const [confirmingInstall, setConfirmingInstall] = useState(false);
  const root = useRef<HTMLDivElement>(null);
  const settingsButton = useRef<HTMLButtonElement>(null);
  const menuButton = useRef<HTMLButtonElement>(null);
  const settingsContent = useRef<HTMLDivElement>(null);
  const quitButton = useRef<HTMLButtonElement>(null);
  const closeSettings = () => { setPanel(null); settingsButton.current?.focus(); };
  useEffect(() => {
    if (updater.status !== "available") setConfirmingInstall(false);
  }, [updater.status, updater.availableVersion]);
  useEffect(() => {
    if (panel === "settings") settingsContent.current?.querySelector<HTMLElement>('button:not(:disabled), select:not(:disabled), input:not(:disabled), summary, [tabindex="0"]')?.focus();
    if (panel === "menu") quitButton.current?.focus();
  }, [panel]);
  useEffect(() => {
    const outside = (e: PointerEvent) => { if (!root.current?.contains(e.target as Node)) setPanel(null); };
    const escape = (e: KeyboardEvent) => {
      if (e.key === "Escape" && panel) { setPanel(null); (panel === "settings" ? settingsButton : menuButton).current?.focus(); }
    };
    document.addEventListener("pointerdown", outside);
    document.addEventListener("keydown", escape);
    return () => { document.removeEventListener("pointerdown", outside); document.removeEventListener("keydown", escape); };
  }, [panel]);

  const showStartupNotice = updater.ready && updater.supported && updater.status === "available" && Boolean(updater.availableVersion) && !updater.noticeDismissed && panel !== "settings";
  const progressPercent = updater.progress && updater.progress.total && updater.progress.total > 0
    ? Math.min(100, Math.round((updater.progress.downloaded / updater.progress.total) * 100))
    : null;

  return <header className="app-header">
    {showStartupNotice && <div className="update-notice" role="status" aria-live="polite" aria-label="Update available">
      <span className="update-notice-text">Update available: <strong>v{updater.availableVersion}</strong></span>
      <div className="update-notice-actions">
        <button type="button" className="header-button update-notice-open" onClick={() => setPanel("settings")}>Review update</button>
        <button type="button" className="header-button update-notice-later" onClick={updater.dismissNotice}>Later</button>
      </div>
    </div>}
    <div className="header-actions" ref={root}>
      <button ref={settingsButton} className={"header-button" + (panel === "settings" ? " active" : "")} aria-expanded={panel === "settings"} aria-controls="settings-panel" onClick={() => setPanel(panel === "settings" ? null : "settings")}><Icon name="settings"/>Settings</button>
      <button className="header-button icon-button" title="About Foxy Scout" aria-label="About Foxy Scout" onClick={() => { setPanel(null); onAbout(); }}><Icon name="about"/></button>
      <button ref={menuButton} className={"header-button icon-button" + (panel === "menu" ? " active" : "")} title="More app actions" aria-label="More app actions" aria-expanded={panel === "menu"} aria-controls="app-actions" onClick={() => setPanel(panel === "menu" ? null : "menu")}><Icon name="more"/></button>
      {panel === "settings" && <section id="settings-panel" className="header-panel settings-panel" aria-label="Settings">
        <div className="settings-panel-heading">
          <div><h2>Preferences</h2><p className="muted">Changes save automatically.</p></div>
          <button className="header-button icon-button settings-close" aria-label="Close settings" title="Close settings" onClick={closeSettings}>
            <Icon name="close"/>
          </button>
        </div>
        <div ref={settingsContent} className="settings-panel-content">
          {settings}
          {updater.ready && <fieldset className="update-section" aria-label="Updates">
            <legend>Updates</legend>
            <div className="update-row">
              <span>Current version</span>
              <span className="update-version">v{updater.currentVersion}</span>
            </div>
            {!updater.supported ? (
              <p className="update-guidance">
                Updates for this installation are managed by your package manager. Use your system updater or install the latest package to update Foxy Scout.
              </p>
            ) : (
              <>
                {updater.status === "checking" && (
                  <div className="update-actions">
                    <span className="update-status" role="status" aria-live="polite">Checking for updates…</span>
                    <button type="button" className="update-button" disabled>Checking…</button>
                  </div>
                )}
                {updater.status === "idle" && (
                  <div className="update-actions">
                    <button type="button" className="update-button" onClick={updater.check}>Check for updates</button>
                  </div>
                )}
                {updater.status === "current" && (
                  <div className="update-actions">
                    <span className="update-status" role="status" aria-live="polite">You’re up to date.</span>
                    <button type="button" className="update-button" onClick={updater.check}>Check for updates</button>
                  </div>
                )}
                {updater.status === "available" && updater.availableVersion && (
                  <div className="update-available-block">
                    <div className="update-row">
                      <span>Available version</span>
                      <span className="update-version update-version-new">v{updater.availableVersion}</span>
                    </div>
                    {!confirmingInstall ? (
                      <div className="update-actions">
                        <button type="button" className="update-button update-button-primary" onClick={() => setConfirmingInstall(true)}>Update to v{updater.availableVersion}</button>
                        {!updater.noticeDismissed && <button type="button" className="update-button" onClick={updater.dismissNotice}>Later</button>}
                      </div>
                    ) : (
                      <div className="update-confirm" role="group" aria-label="Confirm update and restart">
                        <p className="update-confirm-text">Download and install <strong>v{updater.availableVersion}</strong>, then restart Foxy Scout?</p>
                        <div className="update-actions">
                          <button type="button" className="update-button update-button-primary" onClick={() => { setConfirmingInstall(false); updater.install(); }}>Update and restart</button>
                          <button type="button" className="update-button" onClick={() => setConfirmingInstall(false)}>Cancel</button>
                        </div>
                      </div>
                    )}
                  </div>
                )}
                {updater.status === "installing" && (
                  <div className="update-progress" role="status" aria-live="polite">
                    <div className="update-progress-meta">
                      <span>Downloading update{updater.availableVersion ? ` v${updater.availableVersion}` : ""}…</span>
                      <span className="update-version">
                        {progressPercent !== null
                          ? `${progressPercent}% (${formatBytes(updater.progress!.downloaded)} / ${formatBytes(updater.progress!.total!)})`
                          : formatBytes(updater.progress?.downloaded ?? 0)}
                      </span>
                    </div>
                    <div
                      className="update-progress-track"
                      role="progressbar"
                      aria-label="Update download progress"
                      aria-valuemin={0}
                      aria-valuemax={100}
                      aria-valuenow={progressPercent ?? undefined}
                    >
                      <div
                        className={"update-progress-fill" + (progressPercent === null ? " indeterminate" : "")}
                        style={progressPercent !== null ? { width: `${progressPercent}%` } : undefined}
                      />
                    </div>
                  </div>
                )}
                {updater.status === "error" && (
                  <div className="update-error-block">
                    <p className="update-error" role="alert">{updater.error ?? "Could not complete the update."}</p>
                    <div className="update-actions">
                      <button type="button" className="update-button" onClick={updater.retry}>Retry</button>
                    </div>
                  </div>
                )}
              </>
            )}
          </fieldset>}
        </div>
      </section>}
      {panel === "menu" && <div id="app-actions" className="header-panel app-actions"><button ref={quitButton} className="quit-action" onClick={() => { setPanel(null); onQuit(); }}><Icon name="quit"/>Quit Foxy Scout</button></div>}
    </div>
  </header>;
}
