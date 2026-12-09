import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { AlertCircle, Download, LoaderCircle, RefreshCw, Shield } from "lucide-react";
import { promptText } from "./text-prompt";
import { isWorkspaceLocked } from "./workspace-lock-state";
import { counterKey, firewallMbps } from "./firewall-rate";

import { FirewallRuleGrid, UfwRuleGrid, type Chain, type Group, type UfwConfig } from "./FirewallRuleGrid";

type Snapshot = { backend: string; elevated: boolean; sudoRequired: boolean; chains: Chain[]; groups: Group[]; ufwConfig: UfwConfig | null; probes: Record<string, { status: number; output: string }> };
type CounterSample = { time: number; rules: Map<string, { bytes: string | null; config: string }> };

function sampleRates(snapshot: Snapshot, time: number, previous: CounterSample | null) {
  const sample: CounterSample = { time, rules: new Map() };
  const rates = new Map<string, string>();
  for (const chain of snapshot.chains) {
    for (const rule of chain.rules) {
      const key = counterKey(chain, rule);
      const config = JSON.stringify([rule.comment, rule.expressions.map(expression => {
        if (expression && typeof expression === "object" && "counter" in expression && typeof expression.counter !== "string") return { counter: null };
        return expression;
      })]);
      sample.rules.set(key, { bytes: rule.bytes, config });
      const before = previous?.rules.get(key);
      if (previous && before?.config === config) {
        const rate = firewallMbps(before.bytes, rule.bytes, time - previous.time);
        if (rate !== null) rates.set(key, rate);
      }
    }
  }
  return { sample, rates };
}

const probeLabels: Record<string, string> = {
  ufw: "UFW status",
  nft: "nftables ruleset",
  iptables: "IPv4 iptables",
  ip6tables: "IPv6 iptables",
  iptablesNft: "IPv4 iptables (nft backend)",
  ip6tablesNft: "IPv6 iptables (nft backend)",
  iptablesLegacy: "IPv4 legacy iptables",
  ip6tablesLegacy: "IPv6 legacy iptables",
  ufwAdded: "UFW configured rules",
  ufwIpv6: "UFW IPv6 setting",
};
function liveRulesAvailable(snapshot: Snapshot) {
  return Object.entries(snapshot.probes).some(([name, probe]) => !name.startsWith("ufw") && probe.status === 0);
}

export function FirewallManager({ terminalId: connection, server }: { terminalId: string; server: string }) {
  const [snapshot, setSnapshot] = useState<Snapshot | null>(null);
  const [rates, setRates] = useState<Map<string, string>>(() => new Map());
  const [error, setError] = useState("");
  const [capture, setCapture] = useState("");
  const [captureError, setCaptureError] = useState("");
  const [capturing, setCapturing] = useState(false);
  const [retrying, setRetrying] = useState(false);
  const [elevating, setElevating] = useState(false);
  const [elevationError, setElevationError] = useState("");
  const [needsPassword, setNeedsPassword] = useState(false);
  const [view, setView] = useState<"ufw" | "live" | null>(null);
  const [probeDetails, setProbeDetails] = useState<Snapshot["probes"] | null>(null);
  const lifetime = useRef<AbortController | null>(null);
  const retry = useRef<(() => void) | null>(null);
  const counterSample = useRef<CounterSample | null>(null);

  useEffect(() => {
    const controller = new AbortController();
    lifetime.current = controller;
    return () => controller.abort();
  }, []);

  useEffect(() => {
    let stopped = false;
    let running = false;
    let timer: ReturnType<typeof setTimeout>;
    const refresh = async (manual = false) => {
      if (stopped || running || isWorkspaceLocked()) return;
      clearTimeout(timer);
      if (document.hidden && !manual) {
        timer = setTimeout(() => void refresh(), 2000);
        return;
      }
      running = true;
      if (manual) setRetrying(true);
      try {
        const result = await invoke<Snapshot>("firewall_snapshot", { terminalId: connection });
        if (stopped) return;
        const readable = liveRulesAvailable(result);
        setNeedsPassword(result.sudoRequired && !result.elevated);
        if (readable || result.ufwConfig) {
          const next = sampleRates(result, performance.now(), counterSample.current);
          counterSample.current = next.sample;
          setRates(next.rates);
          setSnapshot(result);
          setError("");
          timer = setTimeout(() => void refresh(), 2000);
        } else {
          counterSample.current = null;
          setSnapshot(previous => previous && (liveRulesAvailable(previous) || previous.ufwConfig) ? previous : result);
          setError("Firewall probes could not read a live ruleset.");
          setProbeDetails(result.probes);
        }
      } catch (failure) {
        if (stopped) return;
        counterSample.current = null;
        const message = String(failure);
        setError(message);
      } finally {
        running = false;
        if (!stopped) setRetrying(false);
      }
    };
    retry.current = () => void refresh(true);
    void refresh();
    return () => {
      stopped = true;
      counterSample.current = null;
      retry.current = null;
      clearTimeout(timer);
    };
  }, [connection]);

  async function saveCapture() {
    const signal = lifetime.current?.signal;
    if (!signal || signal.aborted || isWorkspaceLocked()) return;
    setCapturing(true);
    setCapture("");
    setCaptureError("");
    try {
      const path = await invoke<string>("firewall_capture", { terminalId: connection });
      if (!signal.aborted) setCapture(path);
    } catch (failure) {
      if (!signal.aborted) setCaptureError(String(failure));
    } finally {
      if (!signal.aborted) setCapturing(false);
    }
  }

  const elevate = useCallback(async () => {
    const signal = lifetime.current?.signal;
    if (!connection || !signal || signal.aborted || isWorkspaceLocked()) return;
    setElevating(true);
    setElevationError("");
    let password: string | null = null;
    try {
      password = await promptText("Enter the sudo password for this SSH account. Elevation ends when the SSH connection closes or the workspace locks.", "", {
        title: "Elevate firewall inspection",
        secret: true,
        signal,
      });
      if (password === null || signal.aborted || isWorkspaceLocked()) return;
      const operation = invoke<Snapshot>("firewall_elevate", { terminalId: connection, password });
      password = null;
      const result = await operation;
      if (signal.aborted) return;
      setNeedsPassword(result.sudoRequired && !result.elevated);
      if (!liveRulesAvailable(result) && !result.ufwConfig) {
        setProbeDetails(result.probes);
        setElevationError("Elevated inspection completed, but the server did not return a live ruleset.");
        return;
      }
      setSnapshot(result);
      counterSample.current = sampleRates(result, performance.now(), null).sample;
      setRates(new Map());
      setError("");
      retry.current?.();
    } catch (failure) {
      if (signal.aborted) return;
      setElevationError(String(failure));
    } finally {
      password = null;
      if (!signal.aborted) setElevating(false);
    }
  }, [connection]);

  const probes = error && probeDetails ? probeDetails : snapshot?.probes;
  const readable = !!snapshot && liveRulesAvailable(snapshot);
  const ufwAvailable = !!snapshot && (snapshot.backend === "UFW" || !!snapshot.ufwConfig);
  const selectedView = view ?? (ufwAvailable ? "ufw" : "live");
  const autoPrompt = useRef(false);
  useEffect(() => {
    if (!needsPassword || readable || autoPrompt.current) return;
    autoPrompt.current = true;
    const signal = lifetime.current?.signal;
    void invoke<boolean>("firewall_claim_prompt", { terminalId: connection }).then(claimed => {
      if (claimed && !signal?.aborted) void elevate();
    }).catch(() => undefined);
  }, [connection, elevate, needsPassword, readable]);

  const stale = readable && !!error;
  const unavailable = !!error && !readable;
  const partial = readable && !stale && Object.values(snapshot.probes).some(probe => probe.status !== 0 && probe.status !== 127);
  const canElevate = needsPassword;
  const inspecting = retrying || (!snapshot && !error);
  const issue = stale || unavailable || partial;
  const missingTools = !!probes && Object.values(probes).every(probe => probe.status === 127);
  const status = elevating ? "Waiting for sudo authorization" : inspecting ? "Inspecting firewall" : stale ? "Results are out of date"
    : unavailable ? needsPassword ? "Sudo password required" : missingTools ? "No supported firewall tools found" : "Firewall inspection failed" : snapshot?.backend;

  return <section className="firewall-panel" aria-label="Firewall">
    <header className="firewall-heading">
      <Shield size={15} aria-hidden="true" />
      <div><h2>Firewall</h2><small title={server}>{server}</small></div>
      <button className="icon-button" title="Refresh firewall" aria-label="Refresh firewall" disabled={inspecting || capturing || elevating} onClick={() => retry.current?.()}><RefreshCw size={14} aria-hidden="true" /></button>
      {readable && !stale && <button className="icon-button" title="Save configuration capture" aria-label="Save configuration capture" disabled={capturing || elevating} onClick={() => void saveCapture()}><Download size={14} aria-hidden="true" /></button>}
    </header>
    <div className="firewall-content">
    {status && <div className={`firewall-status${issue ? " firewall-status-issue" : ""}`} role="status">
      {inspecting || elevating ? <LoaderCircle className="spin" size={14} aria-hidden="true" />
        : issue ? <AlertCircle size={14} aria-hidden="true" /> : <Shield size={14} aria-hidden="true" />}
      <div><strong>{status}</strong>{snapshot?.elevated && !stale && <small className="firewall-elevated">Elevated</small>}
        {stale ? <p>Showing the last successful inspection.</p>
          : partial ? <p>Some probes were unavailable.</p> : null}
      </div>
    </div>}
    {canElevate && <button className="primary-button firewall-elevate" disabled={capturing || inspecting || elevating} onClick={() => void elevate()}>
      <Shield size={14} aria-hidden="true" />Elevate with sudo
    </button>}
    {elevationError && <p className="firewall-note" role="alert">{elevationError}</p>}
    {captureError && <p className="firewall-note" role="alert">{captureError}</p>}
    {capture && <p className="firewall-note" role="status">Configuration capture saved to <code>{capture}</code></p>}
    {ufwAvailable && <div className="firewall-grid-toolbar firewall-view-switch" role="group" aria-label="Firewall rule view">
      <button className="outline-button" aria-pressed={selectedView === "ufw"} onClick={() => setView("ufw")}>UFW rules</button>
      <button className="outline-button" aria-pressed={selectedView === "live"} onClick={() => setView("live")}>Live rules</button>
    </div>}
    {ufwAvailable && <div hidden={selectedView !== "ufw"}><UfwRuleGrid config={snapshot.ufwConfig} connection={connection} stale={!!error} /></div>}
    {ufwAvailable && selectedView === "live" && !readable && <p className="firewall-note">Live kernel rules are unavailable. See Diagnostics for details.</p>}
    {snapshot && readable && <div hidden={ufwAvailable && selectedView !== "live"}>
      <FirewallRuleGrid backend={snapshot.backend} chains={snapshot.chains} groups={snapshot.groups} connection={connection} rates={rates} stale={stale} />
      {snapshot.groups.length > 0 && <details className="firewall-diagnostics">
        <summary>Address and port groups</summary>
        <ul>{snapshot.groups.map(group => <li key={JSON.stringify([group.family, group.table, group.name])}>
          {group.family} / {group.table} / {group.name} ({group.type}) <code>{JSON.stringify(group.elem ?? [])}</code>
        </li>)}</ul>
      </details>}
    </div>}
    {(probes || error) && <details className="firewall-diagnostics">
      <summary>Diagnostics</summary>
      {error && error !== "Firewall probes could not read a live ruleset." && <p>{error}</p>}
      {Object.entries(probes ?? {}).map(([name, probe]) => <details key={name}>
        <summary>{probeLabels[name] ?? name} <small>{probe.status === 0 ? "Available" : probe.status === 127 ? "Unavailable" : `Exit ${probe.status}`}</small></summary>
        {probe.status === 0 ? <pre>{probe.output || "No entries"}</pre> : <p>{probe.output || (probe.status === 127 ? "Probe command unavailable." : `Probe exited with status ${probe.status}.`)}</p>}
      </details>)}
    </details>}
    </div>
  </section>;
}
