import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
import { counterKey } from "./firewall-rate";
import { ArrowDown, ArrowUp, GripVertical, Pencil, Plus, Search } from "lucide-react";

const directions: Record<string, string> = { input: "Inbound", output: "Outbound", forward: "Forwarding" };
const actions: Record<string, string> = { accept: "Allow", drop: "Drop", reject: "Reject", jump: "Jump", goto: "Go to", return: "Return", continue: "Continue", log: "Log" };
const matchFields = [
  ["source", "Source address"], ["destination", "Destination address"],
  ["sourcePort", "Source port"], ["destinationPort", "Destination port"],
  ["inputInterface", "Input interface"], ["outputInterface", "Output interface"],
] as const;
type MatchField = typeof matchFields[number][0];
export type RuleDraft = Record<MatchField, string> & { protocol: string; action: string; comment: string; counter: boolean };
export type Rule = { handle: number; expressions: unknown[]; comment: string | null; packets: string | null; bytes: string | null; draft: RuleDraft | null };
export type Chain = { family: string; table: string; name: string; hook: string | null; policy: string | null; filter: boolean; reorderRevision: string | null; editRevision: string | null; rules: Rule[] };
export type Group = { family: string; table: string; name: string; type: string; elem?: unknown[] };
type Change = { handle: number | null; draft: RuleDraft };
type Draft = { revision: string; order: number[] | null; changes: Change[] };
type PreviewRule = { expr: unknown[]; comment?: string };
type Preview = { before: PreviewRule[]; after: PreviewRule[]; batch: string };
type Row = { key: string; chain: Chain; index: number; rule?: Rule; changeIndex?: number; values: RuleDraft; changed: boolean };

const emptyRule: RuleDraft = {
  source: "", destination: "", protocol: "", sourcePort: "", destinationPort: "",
  inputInterface: "", outputInterface: "", action: "", comment: "", counter: true,
};
const fields: Record<string, MatchField> = {
  saddr: "source", daddr: "destination", sport: "sourcePort", dport: "destinationPort",
  iifname: "inputInterface", oifname: "outputInterface",
};

function chainKey(chain: Chain) {
  return JSON.stringify([chain.family, chain.table, chain.name]);
}


function object(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : {};
}

function valueText(value: unknown): string {
  if (typeof value === "string" || typeof value === "number") return String(value);
  const item = object(value);
  const prefix = object(item.prefix);
  if (prefix.addr !== undefined) return `${prefix.addr}/${prefix.len}`;
  if (Array.isArray(item.range)) return item.range.map(valueText).join("–");
  if (Array.isArray(item.set)) return item.set.map(valueText).join(", ");
  if (Array.isArray(value)) return value.map(valueText).join(", ");
  return "";
}

function summarize(expressions: unknown[], comment?: string | null): RuleDraft {
  const result = { ...emptyRule, comment: comment ?? "" };
  for (const expression of expressions) {
    if (typeof expression === "string") {
      const option = (flag: string) => expression.match(new RegExp(`(?:^|\\s)${flag}\\s+("(?:[^"\\\\]|\\\\.)*"|\\S+)`))?.[1]?.replace(/^"|"$/g, "") ?? "";
      const target = option("-j") || option("-g");
      result.action = target ? Object.hasOwn(actions, target.toLowerCase()) ? target.toLowerCase() : "jump" : "";
      result.protocol = option("-p").toLowerCase();
      result.source = option("-s");
      result.destination = option("-d");
      result.sourcePort = option("--sport");
      result.destinationPort = option("--dport");
      result.inputInterface = option("-i");
      result.outputInterface = option("-o");
      result.comment ||= option("--comment");
      continue;
    }
    const statement = object(expression);
    const kind = Object.keys(statement)[0];
    if (Object.hasOwn(actions, kind)) {
      if (kind !== "log" || !result.action) result.action = kind;
      continue;
    }
    const match = object(statement.match);
    const left = object(match.left);
    const payload = object(left.payload);
    const meta = object(left.meta);
    const field = fields[String(payload.field ?? meta.key)];
    const value = valueText(match.right);
    if (field && value) result[field] = (match.op === "!=" ? "≠ " : "") + value;
    if (meta.key === "l4proto" || payload.field === "protocol" || payload.field === "nexthdr") {
      result.protocol = value.toLowerCase().replace(/^6$/, "tcp").replace(/^17$/, "udp").replace(/^1$/, "icmp").replace(/^58$/, "icmpv6");
    }
    else if (typeof payload.protocol === "string" && !["ip", "ip6", "ether"].includes(payload.protocol)) result.protocol = payload.protocol;
  }
  return result;
}

function label(values: RuleDraft) {
  return [actions[values.action] ?? (values.action || "Advanced rule"), values.protocol, ...matchFields.map(([field]) => values[field]), values.comment].filter(Boolean).join(" · ");
}

type UfwDirection = "input" | "output" | "forward";
type UfwDraft = { direction: UfwDirection; rule: RuleDraft };
export type UfwConfig = { revision: string; ipv6: boolean; rules: { original: string; draft: UfwDraft | null; families: string | null }[] };
type UfwChange = { target: number | null; draft: UfwDraft };
type UfwPreview = { original: string | null; proposed: string; families: string };

function ufwDraftFamilies(draft: UfwDraft, ipv6: boolean) {
  const addresses = [draft.rule.source, draft.rule.destination].filter(Boolean);
  if (!addresses.length) return ipv6 ? "IPv4 and IPv6" : "IPv4";
  if (addresses.every(address => address.includes(":"))) return ipv6 ? "IPv6" : "IPv6 is disabled";
  if (addresses.every(address => !address.includes(":"))) return "IPv4";
  return "Mixed address families";
}

export function UfwRuleGrid({ config, connection, stale }: { config: UfwConfig | null; connection: string; stale: boolean }) {
  const [pending, setPending] = useState<{ revision: string; changes: UfwChange[] } | null>(null);
  const [editor, setEditor] = useState<{ revision: string; target: number | null; index?: number; draft: UfwDraft } | null>(null);
  const [preview, setPreview] = useState<UfwPreview[] | null>(null);
  const [checking, setChecking] = useState(false);
  const [error, setError] = useState("");
  const drifted = !!pending && pending.revision !== config?.revision;
  const blocked = stale ? "Refresh Firewall before drafting rules."
    : !config ? "Could not read UFW’s configured rules or IPv6 setting. Check Diagnostics and refresh."
    : drifted ? "UFW rules changed. Discard the old draft before editing." : "";

  function open(target: number | null, initial?: UfwDraft, index?: number) {
    if (!config || blocked || checking) return;
    setEditor({ revision: config.revision, target, index, draft: initial ?? { direction: "input", rule: emptyRule } });
  }

  function stage(rule: RuleDraft) {
    if (!editor) return;
    if (!config || editor.revision !== config.revision || blocked) {
      setError("The configured UFW rules changed. Open the editor again after refreshing.");
    } else {
      const changes = [...(pending?.changes ?? [])];
      const index = editor.index ?? (editor.target === null ? -1 : changes.findIndex(change => change.target === editor.target));
      changes[index < 0 ? changes.length : index] = { target: editor.target, draft: { direction: editor.draft.direction, rule } };
      setPending({ revision: config.revision, changes });
      setPreview(null);
      setError("");
    }
    setEditor(null);
  }

  async function validate() {
    if (!pending || blocked || checking) return;
    setChecking(true);
    setError("");
    setPreview(null);
    try {
      setPreview(await invoke<UfwPreview[]>("firewall_preview_ufw", { terminalId: connection, ...pending }));
    } catch (failure) {
      setError(String(failure));
    } finally {
      setChecking(false);
    }
  }

  return <section className="firewall-grid" aria-label="UFW user rules">
    <div className="firewall-grid-toolbar">
      <button className="primary-button" disabled={!!blocked || checking} onClick={() => open(null)}><Plus size={14} /> Add rule</button>
      {pending && <>
        <button className="outline-button" disabled={!!blocked || checking} onClick={() => void validate()}>{checking ? "Checking…" : "Preview changes"}</button>
        <button className="outline-button" disabled={checking} onClick={() => { setPending(null); setPreview(null); setError(""); }}>Discard draft</button>
      </>}
    </div>
    {blocked && <p className="firewall-note" role="status">{blocked}</p>}
    {error && <p className="firewall-note" role="alert">{error}</p>}
    {!!config?.rules.length && <div className="firewall-grid-scroll" tabIndex={0} aria-label="Scrollable UFW user rules">
      <table><thead><tr><th scope="col">Configured rule</th><th scope="col">Direction</th><th scope="col">Address families</th><th scope="col">Edit</th></tr></thead>
        <tbody>{config.rules.map((item, index) => <tr key={index}>
          <td><code>{item.original}</code></td><td>{item.draft ? directions[item.draft.direction] : "—"}</td><td>{item.families ?? "—"}</td>
          <td>{item.draft ? <button className="outline-button" disabled={!!blocked || checking} onClick={() => open(index, pending?.changes.find(change => change.target === index)?.draft ?? item.draft!)} aria-label={`Edit UFW rule ${index + 1}`}>Edit rule</button> : "Unsupported options"}</td>
        </tr>)}</tbody>
      </table>
    </div>}
    {config && !config.rules.length && <p className="firewall-note">No configured UFW user rules.</p>}
    {pending && <section className="firewall-preview" aria-label="UFW drafts">
      <h3>Drafts</h3><ol>{pending.changes.map((change, index) => <li key={index}>
        {change.target === null ? "Add" : "Edit"} · {directions[change.draft.direction]} · {label(change.draft.rule)}
        {config && !drifted && <> · {ufwDraftFamilies(change.draft, config.ipv6)}</>}
        {" "}<button className="outline-button" disabled={!!blocked || checking} onClick={() => open(change.target, change.draft, index)}>Edit draft</button>
      </li>)}</ol>
    </section>}
    {preview && !blocked && <section className="firewall-preview" aria-label="UFW preview">
      <p role="status">UFW dry-run passed for each proposed rule. Changes are staged locally.</p>
      <table><thead><tr><th>Configured</th><th>Proposed</th><th>Address families</th></tr></thead>
        <tbody>{preview.map((item, index) => <tr key={index}><td><code>{item.original ?? "—"}</code></td><td><code>{item.proposed}</code></td><td>{item.families}</td></tr>)}</tbody>
      </table>
    </section>}
    {editor && <RuleEditor initial={editor.draft.rule} ufw={{
      direction: editor.draft.direction,
      editing: editor.target !== null,
      onDirection: direction => setEditor(current => current && { ...current, draft: { ...current.draft, direction } }),
    }} onCancel={() => setEditor(null)} onStage={stage} />}
  </section>;
}

function RuleEditor({ chain, groups = [], initial, row, rate, ufw, onCancel, onStage }: {
  chain?: Chain; groups?: Group[]; initial: RuleDraft; row?: Row; rate?: string;
  ufw?: { direction: UfwDirection; editing: boolean; onDirection: (direction: UfwDirection) => void };
  onCancel: () => void; onStage: (draft: RuleDraft) => void;
}) {
  const [draft, setDraft] = useState(initial);
  const dialog = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    const element = dialog.current;
    element?.showModal();
    return () => element?.close();
  }, []);
  const compatible = groups.filter(group => group.family === chain?.family && group.table === chain?.table);
  const addressGroups = compatible.filter(group => group.type === "ipv4_addr" && chain?.family !== "ip6" || group.type === "ipv6_addr" && chain?.family !== "ip");
  const portGroups = compatible.filter(group => group.type === "inet_service");
  return <dialog ref={dialog} className="firewall-rule-editor" aria-labelledby="firewall-editor-title" onCancel={event => { event.preventDefault(); onCancel(); }}>
    <form onSubmit={event => {
      event.preventDefault();
      onStage({ ...draft, ...Object.fromEntries(matchFields.map(([field]) => [field, draft[field].trim()])) });
    }}>
      <h2 id="firewall-editor-title">{row || ufw?.editing ? "Edit rule" : "Add rule"}</h2>
      <p>{ufw ? "UFW user rule" : chain && `${chain.family} / ${chain.table} / ${chain.name}`}</p>
      <fieldset><legend>Match</legend>
        {ufw && <label>Direction<select value={ufw.direction} onChange={event => {
          const direction = event.target.value as UfwDirection;
          ufw.onDirection(direction);
          setDraft(current => ({ ...current,
            inputInterface: direction === "output" ? "" : current.inputInterface,
            outputInterface: direction === "input" ? "" : current.outputInterface,
          }));
        }}>
          {Object.entries(directions).map(([direction, name]) => <option key={direction} value={direction}>{name}</option>)}
        </select></label>}
        <label>Protocol<select value={draft.protocol} onChange={event => setDraft({ ...draft, protocol: event.target.value, ...(event.target.value || ufw ? {} : { sourcePort: "", destinationPort: "" }) })}>
          <option value="">{ufw ? "Any (TCP/UDP with ports)" : "Any"}</option><option value="tcp">TCP</option><option value="udp">UDP</option>
        </select></label>
        {matchFields.map(([field, title]) => {
          const isPort = field.endsWith("Port");
          const isAddress = field === "source" || field === "destination";
          return <label key={field}>{title}<input value={draft[field]} maxLength={isPort || isAddress ? 128 : 15}
            disabled={isPort && !draft.protocol && !ufw || field === "inputInterface" && ufw?.direction === "output" || field === "outputInterface" && ufw?.direction === "input"}
            list={ufw ? undefined : isAddress ? "firewall-address-groups" : isPort ? "firewall-port-groups" : undefined}
            placeholder={isAddress ? ufw ? "Any IP or CIDR" : "Any IP, CIDR, or @group" : isPort ? ufw ? "Any port or range" : "Any port, range, or @group" : "Any interface"}
            onChange={event => setDraft({ ...draft, [field]: event.target.value })} /></label>;
        })}
        <datalist id="firewall-address-groups">{addressGroups.map(group => <option key={group.name} value={`@${group.name}`} />)}</datalist>
        <datalist id="firewall-port-groups">{portGroups.map(group => <option key={group.name} value={`@${group.name}`} />)}</datalist>
      </fieldset>
      <fieldset><legend>Action</legend>
        <label>Verdict<select required value={draft.action} onChange={event => setDraft({ ...draft, action: event.target.value })}>
          <option value="">Choose an action</option>
          {["accept", "drop", "reject"].map(action => <option key={action} value={action}>{ufw && action === "drop" ? "Deny" : actions[action]}</option>)}
        </select></label>
        <label>Comment<input maxLength={127} value={draft.comment} onChange={event => setDraft({ ...draft, comment: event.target.value })} /></label>
      </fieldset>
      {!ufw && <fieldset><legend>Statistics</legend>
        <label className="firewall-checkbox"><input type="checkbox" checked={draft.counter} onChange={event => setDraft({ ...draft, counter: event.target.checked })} /> Count matching packets and bytes</label>
        {row?.rule && <p>{row.rule.packets ?? "—"} packets · {row.rule.bytes ?? "—"} bytes · {rate ?? "—"} Mbps</p>}
      </fieldset>}
      <footer><button type="button" className="outline-button" onClick={onCancel}>Cancel</button><button className="primary-button">Stage rule</button></footer>
    </form>
  </dialog>;
}

function AddChainPicker({ chains, onChoose, onCancel }: {
  chains: Chain[]; onChoose: (chain: Chain) => void; onCancel: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [selected, setSelected] = useState("");
  useEffect(() => {
    const element = dialog.current;
    element?.showModal();
    return () => element?.close();
  }, []);
  const chain = chains.find(chain => chainKey(chain) === selected);
  return <dialog ref={dialog} className="firewall-rule-editor" aria-labelledby="firewall-chain-picker-title" onCancel={event => { event.preventDefault(); onCancel(); }}>
    <form onSubmit={event => { event.preventDefault(); if (chain) onChoose(chain); }}>
      <h2 id="firewall-chain-picker-title">Choose a chain</h2>
      <fieldset><label>Chain<select required value={selected} onChange={event => setSelected(event.target.value)}>
        <option value="">Select a filter chain</option>
        {chains.map(item => <option key={chainKey(item)} value={chainKey(item)}>
          {item.family}/{item.table}/{item.name} · {directions[item.hook ?? ""] ?? item.hook}
        </option>)}
      </select></label></fieldset>
      <footer><button type="button" className="outline-button" onClick={onCancel}>Cancel</button><button className="primary-button" disabled={!chain}>Continue</button></footer>
    </form>
  </dialog>;
}

export function FirewallRuleGrid({ backend, chains, groups, connection, rates, stale }: {
  backend: string; chains: Chain[]; groups: Group[]; connection: string; rates: Map<string, string>; stale: boolean;
}) {
  const [search, setSearch] = useState("");
  const [direction, setDirection] = useState("");
  const [action, setAction] = useState("");
  const [protocol, setProtocol] = useState("");
  const [chainFilter, setChainFilter] = useState("");
  const [selected, setSelected] = useState("");
  const [drafts, setDrafts] = useState<Record<string, Draft>>({});
  const [editor, setEditor] = useState<{ chain: Chain; row?: Row } | null>(null);
  const [choosingChain, setChoosingChain] = useState(false);
  const [preview, setPreview] = useState<{ key: string; revision: string; data: Preview } | null>(null);
  const [error, setError] = useState("");
  const [checking, setChecking] = useState(false);
  const drag = useRef<number | null>(null);
  const table = useRef<HTMLTableElement>(null);
  const revealDraft = useRef("");
  useEffect(() => {
    if (selected && revealDraft.current === selected) {
      revealDraft.current = "";
      table.current?.querySelector("tr.selected")?.scrollIntoView({ block: "nearest", inline: "nearest" });
    }
  }, [selected]);
  const filterChains = chains.filter(chain => chain.filter && Object.hasOwn(directions, chain.hook ?? "") || chain.hook === null && chain.table === "filter");
  const query = search.trim().toLowerCase();
  const visibleRows = filterChains.flatMap(chain => {
    const key = chainKey(chain);
    if ((chainFilter && key !== chainFilter) || (direction && chain.hook !== direction)) return [];
    const draft = drafts[key]?.revision === chain.editRevision ? drafts[key] : undefined;
    const byHandle = new Map(chain.rules.map(rule => [rule.handle, rule]));
    const rows: Row[] = (draft?.order ?? chain.rules.map(rule => rule.handle)).flatMap((handle, index) => {
      const rule = byHandle.get(handle);
      if (!rule) return [];
      const changeIndex = draft?.changes.findIndex(change => change.handle === handle) ?? -1;
      const values = draft?.changes[changeIndex]?.draft ?? rule.draft ?? summarize(rule.expressions, rule.comment);
      return [{ key: counterKey(chain, rule), chain, index, rule, changeIndex: changeIndex >= 0 ? changeIndex : undefined, values, changed: changeIndex >= 0 || chain.rules[index]?.handle !== handle }];
    });
    draft?.changes.forEach((change, changeIndex) => {
      if (change.handle === null) rows.push({ key: `${key}:new:${changeIndex}`, chain, changeIndex, index: rows.length, values: change.draft, changed: true });
    });
    return rows.filter(row => (!action || row.values.action === action)
      && (!protocol || row.values.protocol === protocol)
      && (!query || [chain.name, chain.family, chain.table, label(row.values), JSON.stringify(row.rule?.expressions ?? "")].join(" ").toLowerCase().includes(query)));
  });
  const selectedRow = visibleRows.find(row => row.key === selected);
  const editorRow = editor?.row && (visibleRows.find(row => row.key === editor.row?.key) ?? editor.row);
  const editableChains = filterChains.filter(chain => chain.editRevision && (!direction || chain.hook === direction));
  const selectedChain = filterChains.find(chain => chainKey(chain) === chainFilter) ?? selectedRow?.chain
    ?? (editableChains.length === 1 ? editableChains[0] : undefined);
  const key = selectedChain ? chainKey(selectedChain) : "";
  const draft = drafts[key];
  const drifted = !!draft && draft.revision !== selectedChain?.editRevision;
  const editReady = !!selectedChain?.editRevision && !drifted && !stale && !checking;
  const addChains = filterChains.filter(chain => chain.editRevision);
  const readyChains = addChains.filter(chain => !drafts[chainKey(chain)] || drafts[chainKey(chain)].revision === chain.editRevision);
  const addUnavailable = stale ? "Refresh Firewall to add rules using the latest configuration."
    : backend === "UFW" ? "Switch to UFW rules to add or edit configured rules."
    : backend.startsWith("iptables") || backend === "Mixed firewall configuration" ? `${backend} is read-only in the live rules view.`
    : !addChains.length ? "No editable native nftables filter chains were found."
    : drifted ? "Discard the draft for this chain before adding rules."
    : !readyChains.length ? "Discard an out-of-date chain draft before adding rules." : "";
  const canEdit = editReady && !!selectedRow && (!!selectedRow.rule?.draft || selectedRow.changeIndex !== undefined);
  const canMove = editReady && !!selectedChain?.reorderRevision && !!chainFilter && !query && !action && !protocol && !direction;
  const activePreview = preview && !stale && preview.key === key && preview.revision === selectedChain?.editRevision ? preview.data : null;

  function modify(chain: Chain, update: (current: Draft) => Draft) {
    if (!chain.editRevision) return;
    const key = chainKey(chain);
    setDrafts(current => ({ ...current, [key]: update(current[key] ?? { revision: chain.editRevision!, order: null, changes: [] }) }));
    setPreview(null);
    setError("");
  }

  function stageRule(value: RuleDraft) {
    if (!editor) return;
    const current = filterChains.find(chain => chainKey(chain) === chainKey(editor.chain));
    if (!current || current.editRevision !== editor.chain.editRevision || stale) {
      setError("The live chain changed. Open the editor again to use the current rules.");
      setEditor(null);
      return;
    }
    const row = editor.row;
    const chainId = chainKey(current);
    const changeIndex = row?.changeIndex ?? drafts[chainId]?.changes.length ?? 0;
    modify(current, draft => {
      const changes = [...draft.changes];
      changes[changeIndex] = { handle: row?.rule?.handle ?? null, draft: value };
      return { ...draft, changes };
    });
    setChainFilter(chainId);
    if (!row) {
      const draftKey = `${chainId}:new:${changeIndex}`;
      revealDraft.current = draftKey;
      setSelected(draftKey);
      setSearch("");
      setDirection("");
      setAction("");
      setProtocol("");
    }
    setEditor(null);
  }

  function addRule() {
    if (addUnavailable || checking) return;
    const target = chainFilter || (selectedRow ? chainKey(selectedRow.chain) : "");
    const chain = readyChains.find(chain => chainKey(chain) === target) ?? (readyChains.length === 1 ? readyChains[0] : undefined);
    if (chain) setEditor({ chain });
    else setChoosingChain(true);
  }

  function move(from: number, to: number) {
    if (!canMove || !selectedChain || from === to || from < 0 || to < 0 || from >= selectedChain.rules.length || to >= selectedChain.rules.length) return;
    modify(selectedChain, current => {
      const order = [...(current.order ?? selectedChain.rules.map(rule => rule.handle))];
      order.splice(to, 0, ...order.splice(from, 1));
      return { ...current, order };
    });
  }

  async function check() {
    if (!selectedChain || !draft || !editReady) return;
    setChecking(true);
    setError("");
    setPreview(null);
    try {
      const { family, table, name } = selectedChain;
      const data = await invoke<Preview>("firewall_preview_reorder", {
        terminalId: connection,
        request: { family, table, chain: name, ...draft },
      });
      setPreview({ key, revision: draft.revision, data });
    } catch (failure) {
      setError(String(failure));
    } finally {
      setChecking(false);
    }
  }

  function navigate(event: KeyboardEvent<HTMLTableRowElement>, row: Row, index: number) {
    if (event.key === "Enter" && row.key === selected && canEdit) {
      event.preventDefault();
      setEditor({ chain: row.chain, row });
    } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const previous = event.currentTarget.previousElementSibling;
      const next = event.currentTarget.nextElementSibling;
      const offset = event.key === "ArrowDown" ? 1 : -1;
      if (visibleRows[index + offset]) setSelected(visibleRows[index + offset].key);
      ((offset > 0 ? next : previous) as HTMLElement | null)?.focus();
    }
  }

  return <section className="firewall-grid" aria-label="Filter rules">
    <div className="firewall-grid-toolbar">
      <button className="primary-button" aria-describedby={addUnavailable ? "firewall-add-unavailable" : undefined} disabled={!!addUnavailable || checking} onClick={addRule}><Plus size={14} /> Add rule</button>
      <button className="outline-button" disabled={!canEdit} onClick={() => selectedRow && setEditor({ chain: selectedRow.chain, row: selectedRow })}><Pencil size={13} /> Edit rule</button>
      {canMove && <><button className="icon-button" aria-label="Move rule up" disabled={!selectedRow?.rule || selectedRow.index === 0} onClick={() => selectedRow && move(selectedRow.index, selectedRow.index - 1)}><ArrowUp size={14} /></button>
        <button className="icon-button" aria-label="Move rule down" disabled={!selectedRow?.rule || selectedRow.index >= selectedChain.rules.length - 1} onClick={() => selectedRow && move(selectedRow.index, selectedRow.index + 1)}><ArrowDown size={14} /></button></>}
      {draft && <><button className="outline-button" disabled={!editReady} onClick={() => void check()}>{checking ? "Checking…" : "Preview changes"}</button>
        <button className="outline-button" disabled={checking} onClick={() => {
          setDrafts(current => Object.fromEntries(Object.entries(current).filter(([item]) => item !== key)));
          setPreview(null);
          setError("");
        }}>Discard draft</button></>}
    </div>
    {addUnavailable && <p className="firewall-note" id="firewall-add-unavailable" role="status">{addUnavailable}</p>}
    <div className="firewall-grid-filters">
      <label className="firewall-search"><Search size={14} /><input aria-label="Search rules" placeholder="Search rules" value={search} onChange={event => setSearch(event.target.value)} /></label>
      <select aria-label="Direction" value={direction} onChange={event => { setDirection(event.target.value); setChainFilter(""); }}>
        <option value="">All directions</option>{Object.entries(directions).map(([key, title]) => <option key={key} value={key}>{title}</option>)}
      </select>
      <select aria-label="Chain" value={chainFilter} onChange={event => setChainFilter(event.target.value)}>
        <option value="">All chains</option>{filterChains.filter(chain => !direction || chain.hook === direction).map(chain => <option key={chainKey(chain)} value={chainKey(chain)}>{chain.family}/{chain.table}/{chain.name}</option>)}
      </select>
      <select aria-label="Action" value={action} onChange={event => setAction(event.target.value)}>
        <option value="">All actions</option>{Object.entries(actions).map(([key, title]) => <option key={key} value={key}>{title}</option>)}
      </select>
      <select aria-label="Protocol" value={protocol} onChange={event => setProtocol(event.target.value)}>
        <option value="">All protocols</option>{["tcp", "udp", "icmp", "icmpv6", "sctp", "esp", "gre", "ah"].map(item => <option key={item} value={item}>{item.toUpperCase()}</option>)}
      </select>
    </div>
    {error && <p className="firewall-note" role="alert">{error}</p>}
    {selectedChain?.policy && <p className="firewall-note">Default policy {selectedChain.policy}</p>}
    <div className="firewall-grid-scroll" tabIndex={0} aria-label="Scrollable filter rule table">
      <table ref={table}><thead><tr>{["#", "Action", "Chain", "Source", "Destination", "Protocol", "Src. port", "Dst. port", "In interface", "Out interface", "Bytes", "Packets", "Mbps"].map(title => <th key={title} scope="col">{title}</th>)}</tr></thead>
        <tbody>{visibleRows.map((row, index) => {
          const rate = row.rule && !stale ? rates.get(counterKey(row.chain, row.rule)) : undefined;
          return <tr key={row.key} tabIndex={row.key === (selectedRow?.key ?? visibleRows[0]?.key) ? 0 : -1}
            className={row.key === selected ? "selected" : ""} onClick={() => setSelected(row.key)}
            onFocus={() => setSelected(row.key)} onKeyDown={event => navigate(event, row, index)}
            onDoubleClick={() => { if (row.chain.editRevision && !stale && !checking && (row.rule?.draft || row.changeIndex !== undefined)) setEditor({ chain: row.chain, row }); }}
            onDragOver={event => { if (canMove && drag.current !== null && row.rule) event.preventDefault(); }}
            onDrop={event => { event.preventDefault(); if (drag.current !== null && row.rule) move(drag.current, row.index); drag.current = null; }}>
            <td>{canMove && row.rule && <span className="firewall-grip" draggable onDragStart={event => { drag.current = row.index; event.dataTransfer.setData("text/plain", String(row.index)); }} onDragEnd={() => { drag.current = null; }}><GripVertical size={12} /></span>}{row.index + 1}</td>
            <td><strong className={`firewall-verdict ${row.values.action === "accept" ? "allow" : ["drop", "reject"].includes(row.values.action) ? "deny" : ""}`}>{actions[row.values.action] ?? (row.values.action || "Advanced")}</strong>
              {row.changed && <small> Draft</small>}{row.values.comment && <small className="firewall-grid-comment">{row.values.comment}</small>}</td>
            <td title={`${row.chain.family}/${row.chain.table}`}>{row.chain.name}</td>
            {[row.values.source, row.values.destination, row.values.protocol.toUpperCase(), row.values.sourcePort,
              row.values.destinationPort, row.values.inputInterface, row.values.outputInterface].map((value, column) => <td key={column}>{value || "—"}</td>)}
            <td className="numeric">{row.rule?.bytes ?? "—"}</td><td className="numeric">{row.rule?.packets ?? "—"}</td><td className="numeric">{rate ?? "—"}</td>
          </tr>;
        })}</tbody>
      </table>
    </div>
    {!visibleRows.length && <p className="firewall-note">No matching filter rules.</p>}
    {selectedRow?.rule && <details className="firewall-diagnostics" key={selectedRow.key}><summary>Selected rule expressions</summary><pre>{JSON.stringify(selectedRow.rule.expressions, null, 2)}</pre></details>}
    {activePreview && <div className="firewall-preview">
      <p role="status">Server validation passed. Changes are staged locally.</p>
      <table><thead><tr><th>Position</th><th>Live</th><th>Proposed</th></tr></thead><tbody>
        {activePreview.after.map((after, index) => {
          const before = activePreview.before[index];
          if (JSON.stringify(before) === JSON.stringify(after)) return null;
          return <tr key={index}><td>{index + 1}</td><td>{before ? label(summarize(before.expr, before.comment)) : "—"}</td><td>{label(summarize(after.expr, after.comment))}</td></tr>;
        })}
      </tbody></table>
      <details><summary>nftables configuration preview</summary><pre>{activePreview.batch}</pre></details>
    </div>}
    {choosingChain && <AddChainPicker chains={stale ? [] : readyChains} onCancel={() => setChoosingChain(false)} onChoose={chain => {
      setChoosingChain(false);
      setEditor({ chain });
    }} />}
    {editor && <RuleEditor chain={editor.chain} groups={groups} initial={editor.row?.values ?? emptyRule} row={editorRow}
      rate={editorRow?.rule ? rates.get(counterKey(editor.chain, editorRow.rule)) : undefined} onCancel={() => setEditor(null)} onStage={stageRule} />}
  </section>;
}
