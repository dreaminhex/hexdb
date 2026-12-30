// Run with `npm test`. The admin UI names every setting in plain words (src/lib/settings-catalog.ts);
// these check that list against the settings the server has, so a new one can't be forgotten.
import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { test } from "node:test"
import { AREAS, locate, score } from "../src/lib/areas.ts"
import { SETTINGS, TOPICS } from "../src/lib/settings-catalog.ts"

const rust = (file) => readFileSync(new URL(`../../hexdb_core/src/${file}`, import.meta.url), "utf8")
const keys = (text, pattern) => [...text.matchAll(pattern)].map((m) => m[1])
const shared = keys(rust("lattice_config.rs").split("pub const CONFIG:")[1].split("\n];")[0], /^\s+(?:def|text|secret)\("([^"]+)"/gm)
const own = keys(rust("settings.rs").split("pub const SETTINGS:")[1].split("\n];")[0], /^\s+(?:int|boolean)\("([^"]+)"/gm)

test("every setting the server has is listed, and nothing else", () => {
  assert.ok(shared.length > 70 && own.length > 25, `read ${shared.length} and ${own.length}`)
  assert.deepEqual([...shared, ...own].filter((k) => !SETTINGS[k]), [], "missing from the list")
  assert.deepEqual(Object.keys(SETTINGS).filter((k) => !shared.includes(k) && !own.includes(k)), [], "not in the server")
})

test("names are plain, and settings belong to a topic", () => {
  for (const [key, s] of Object.entries(SETTINGS)) {
    assert.ok(TOPICS.some((t) => t.id === s.topic), key)
    assert.ok(s.title && !/_|^[a-z]/.test(s.title), `${key}: "${s.title}"`)
    assert.ok(!s.title.endsWith("."), key)
  }
})

test("no topic opens on a wall of settings", () => {
  const defaults = (key) => ({ "ai.provider": "none", "sharing.enabled": true })[key]
  for (const t of TOPICS) {
    const first = Object.values(SETTINGS).filter((s) => s.topic === t.id && !s.advanced && !s.card && (!s.when || s.when(defaults)))
    assert.ok(first.length <= 8, `${t.id} shows ${first.length}`)
  }
})

test("people find things by the words they'd use", () => {
  const everything = [
    ...AREAS.flatMap((a) => a.pages.map((p) => ({ to: p.route, title: p.title, words: `${p.words} ${a.title} ${p.blurb}` }))),
    ...TOPICS.map((t) => ({ to: `/settings/${t.id}`, title: t.title, words: t.words })),
    ...Object.entries(SETTINGS).map(([key, s]) => ({ to: `/settings/${s.topic}`, title: s.title, words: `${s.help} ${s.words ?? ""} ${key} ${key.replace(/[._]/g, " ")}` })),
  ]
  const top = (typed) =>
    everything
      .map((e) => ({ e, rank: score(typed, e.title, e.words) }))
      .filter((r) => r.rank > 0)
      .sort((a, b) => b.rank - a.rank)
      .slice(0, 3)
      .map((r) => r.e.to)
  for (const [typed, to] of [
    ["clamav", "/settings/files"],
    ["virus", "/settings/files"],
    ["smtp", "/settings/email"],
    ["add user", "/users"],
    ["password", "/settings/signin"],
    ["restore", "/deletes"],
    ["undelete", "/deletes"],
    ["openai", "/settings/ai"],
    ["slack", "/integrations"],
    ["disk space", "/settings/performance"],
    ["configuration", "/settings"],
    ["audit trail", "/audit"],
    ["cors", "/settings/apps"],
    ["rollback", "/settings/history"],
    ["sso", "/settings/signin"],
    ["backup", "/settings/backups"],
    ["table", "/tessellations"],
  ]) {
    assert.ok(top(typed).includes(to), `"${typed}" gave ${top(typed).join(", ")}`)
  }
  assert.equal(score("zebra", "Email", "smtp"), 0)
})

test("every address belongs to one area", () => {
  const routes = AREAS.flatMap((a) => a.pages.map((p) => p.route))
  assert.equal(new Set(routes).size, routes.length)
  assert.equal(locate("/settings/files").area.id, "settings")
  assert.equal(locate("/quarantine").area.id, "files")
  assert.equal(locate("/nowhere"), null)
  assert.ok(AREAS.length <= 11, "keep the menu short")
})
