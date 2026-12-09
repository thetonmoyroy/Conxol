import assert from "node:assert/strict";
import test from "node:test";
import { firewallMbps } from "../src/firewall-rate.ts";

test("uses elapsed time and retains precision past the JavaScript safe integer range", () => {
  assert.equal(firewallMbps("90071992547409930", "90071992548659930", 2500), "4.00");
  assert.equal(firewallMbps("500", "500", 1750), "0.00");
  assert.equal(firewallMbps("500", "501", 2000), "<0.01");
});

test("omits the rate when a counter is unavailable, resets, or lacks a time interval", () => {
  assert.equal(firewallMbps(null, "100", 2000), null);
  assert.equal(firewallMbps("100", null, 2000), null);
  assert.equal(firewallMbps("100", "10", 2000), null);
  assert.equal(firewallMbps("10", "100", 0), null);
});
