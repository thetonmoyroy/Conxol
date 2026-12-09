export function firewallMbps(previous: string | null, current: string | null, elapsedMs: number): string | null {
  if (previous === null || current === null || !/^\d+$/.test(previous) || !/^\d+$/.test(current) || !Number.isFinite(elapsedMs) || elapsedMs <= 0) return null;
  const delta = BigInt(current) - BigInt(previous);
  if (delta < 0n) return null;
  const mbps = Number(delta) * 8 / (elapsedMs * 1000);
  return mbps > 0 && mbps < 0.01 ? "<0.01" : mbps.toFixed(2);
}
export function counterKey(chain: { family: string; table: string; name: string }, rule: { handle: number }) {
  return JSON.stringify([chain.family, chain.table, chain.name, rule.handle]);
}

