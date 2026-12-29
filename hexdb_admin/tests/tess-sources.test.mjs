import { test } from "node:test"
import assert from "node:assert/strict"
import { candidates, pageContext, scopeSummary } from "../src/lib/tess-sources.ts"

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

const page = {id:"wiki",provider:"atlassian",operations:["confluence.page"],resources:["page:65958"]}
const wiki = [team, single, page, github]
test("an exact page wins over general space access, without guessing from unrelated numbers", () => {
  for (const q of [
    "Can you provide a link to page 65958? Or tell me what's on it?",
    "You listed page 65958 from Atlassian. It's a Confluence page. What is the name of the page?",
    "Open https://hexdb.atlassian.net/wiki/pages/viewpage.action?pageId=65958",
    "Confluence page #65958", "read page ID: 65958", "Confluence 65958",
  ]) assert.deepEqual(candidates(q, wiki), [page])
  assert.deepEqual(candidates("Which order has number 65958?", wiki), [])
  assert.deepEqual(candidates("page 659580",wiki), [team])
  assert.equal(candidates("page 65958", [...wiki, {...page,id:"other"}]).length, 2)
})
test("a short page follow-up uses one approved source or the previous verified page", () => {
  const previous = [{kind:"external",operation:"confluence.page",connection:"wiki",resource:"65958",ok:true,links:[]}]
  assert.equal(pageContext("What's its title?",wiki,previous).id, "65958")
  assert.equal(pageContext("What is the name of that page?",wiki).id,"65958")
  assert.equal(pageContext("What is its title?",sources,previous),undefined)
  assert.equal(pageContext("Show me page 123",wiki,previous),undefined)
  assert.equal(pageContext("Show me the database",wiki,previous),undefined)
  assert.equal(pageContext("What's its title?",wiki,[{...previous[0],ok:false}]),undefined)
  assert.equal(pageContext("What's on that page?",[...wiki,{...page,id:"other"}]),undefined)
})
