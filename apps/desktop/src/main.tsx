import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "@xterm/xterm/css/xterm.css";
import "./styles.css";
import "./mobile.css";
import "./setup-wizard.css";
import "./sftp-browser.css";
import "./remote-monitor-strip.css";
import App from "./App";
import { DetachedTerminal } from "./DetachedTerminal";
import { WorkspaceSecurity } from "./WorkspaceSecurity";
import { PptpBrowser } from "./PptpBrowser";
import { FirstRunSetup } from "./SetupWizard";
import { FirewallWindow } from "./FirewallWindow";

if (/Android/i.test(navigator.userAgent)) document.documentElement.classList.add("android");
const view = new URLSearchParams(location.search);
if (view.has("firewall-view")) document.documentElement.classList.add("firewall-view");

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    {view.has("firewall-view") ? <WorkspaceSecurity><FirewallWindow theme={view.get("theme")} /></WorkspaceSecurity>
      : location.search === "?pptp-browser" ? <PptpBrowser /> : location.search === "?terminal-view" ? <WorkspaceSecurity><DetachedTerminal /></WorkspaceSecurity> : <WorkspaceSecurity><FirstRunSetup><App /></FirstRunSetup></WorkspaceSecurity>}
  </StrictMode>,
);
