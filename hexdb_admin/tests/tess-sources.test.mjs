import { test } from "node:test"
import assert from "node:assert/strict"
import { candidates, scopeSummary } from "../src/lib/tess-sources.ts"

const team = { id: "a", provider: "atlassian", operations: ["jira.board","confluence.space"], resources: ["board:2","space:HexDB"] }
const single = { id: "b", provider: "atlassian", operations: ["jira.issue"], resources: ["issue:OPS-13"] }
const github = {id:"gh", provider:"github"}
const sources = [team, single, github, {id:"other", provider:"custom"}]

test("Tess chooses a capable source for plain language and exact approved keys", () => {
  for (const q of ["Do we have open issues?", "What about my open Jira tickets?", "Show my backlog", "What pages are in Confluence?"]) {
    assert.deepEqual(candidates(q, sources),[team])
  }
  assert.deepEqual(candidates("What is the status of OPS-13?", sources), [single])
  assert.deepEqual(candidates("Latest HexDB release?", sources), [github])
  assert.equal(scopeSummary(team), "Jira board 2 · Confluence space HexDB")
})
test("local and ambiguous questions never silently pick one provider", () => {
  assert.deepEqual(candidates("How many customers are there?", sources), [])
  assert.deepEqual(candidates("OPS-130", sources), [])
  assert.deepEqual(candidates("open issues", [single]), [single])
  assert.equal(candidates("open issues", [...sources,{...team,id:"c"}]).length, 2)
  assert.ok(candidates("compare Jira with GitHub", sources).length > 1)
})
