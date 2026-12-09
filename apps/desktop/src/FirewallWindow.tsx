import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { FirewallManager } from "./FirewallManager";
import { useWorkspaceLock } from "./workspace-lock-state";

type Target = { terminalId: string; server: string };

export function FirewallWindow({ theme }: { theme: string | null }) {
  const { status } = useWorkspaceLock();
  const mode = theme === "light" || theme === "dark" ? theme : "system";
  return <main className={`app-shell theme-${mode} firewall-window`}>
    {status?.locked === false && <ConnectedFirewall />}
  </main>;
}

function ConnectedFirewall() {
  const [target, setTarget] = useState<Target | null>(null);
  const [disconnected, setDisconnected] = useState(false);
  const [error, setError] = useState("");
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    let disposed = false;
    let terminalId: string | undefined;
    const applyState = (payload: { terminalId: string; state: string }) => {
      if (!disposed && payload.terminalId === terminalId) {
        setDisconnected(payload.state !== "connected");
      }
    };
    const state = listen<{ terminalId: string; state: string }>("ssh://state", ({ payload }) => applyState(payload));
    const closed = listen<{ terminalId: string }>("ssh://closed", ({ payload }) => applyState({ ...payload, state: "disconnected" }));
    void Promise.allSettled([state, closed]).then(async () => {
      if (disposed) return;
      try {
        const result = await invoke<Target>("firewall_window_context");
        if (disposed) return;
        terminalId = result.terminalId;
        setTarget(result);
        void getCurrentWindow().setTitle(`Firewall — ${result.server}`).catch(() => undefined);
      } catch (failure) {
        if (!disposed) setError(String(failure));
      }
    });
    return () => {
      disposed = true;
      for (const subscription of [state, closed]) void subscription.then(stop => stop()).catch(() => undefined);
    };
  }, [attempt]);

  if (!target || disconnected) {
    return <div className="firewall-window-state">
      <p role="status">{disconnected ? "SSH session disconnected. Reconnect from the terminal to resume inspection."
        : error ? `Could not open Firewall for this SSH session. ${error}`
        : "Opening Firewall…"}</p>
      {!disconnected && error && <button className="outline-button" onClick={() => {
        setError("");
        setAttempt(value => value + 1);
      }}>Retry</button>}
    </div>;
  }
  return <FirewallManager terminalId={target.terminalId} server={target.server} />;
}
