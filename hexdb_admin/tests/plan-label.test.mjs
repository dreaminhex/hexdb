// Run with `npm test` (Node's own test runner; it reads the TypeScript source directly).
import assert from "node:assert/strict"
import { test } from "node:test"
import { planLabel } from "../src/lib/plan-label.ts"

test("withheld details aren't called a full scan", () => {
  assert.equal(planLabel({ indexes: [], path: null, scanned: 2 }), "Execution details unavailable")
})

test("a full scan is one only when the server says so", () => {
  assert.equal(planLabel({ indexes: [], path: "full scan", scanned: 40 }), "Full scan · read 40")
  assert.equal(planLabel({ indexes: [], path: "id order", scanned: 26 }), "ID order · read 26")
})

test("indexes are named", () => {
  assert.equal(planLabel({ indexes: ["email", "phone"], path: "index lookup", scanned: 3 }), "via email, phone · read 3")
})

test("a split lattice's plan has no indexes of its own", () => {
  const part = (partition, scanned) => ({ partition, plan: { indexes: [], path: "full scan", scanned } })
  assert.equal(planLabel({ path: "fan-out", partitions: [part(0, 4), part(1, 5)] }), "2 partitions · read 9")
  assert.equal(planLabel({ path: "fan-out", partitions: [part(0, 4), { partition: 1, plan: null }] }), "2 partitions")
})
