import assert from "node:assert/strict"
import { test } from "node:test"
import { accessText, atlassianResources, atlassianSite, itemLink, itemName, readItems } from "../src/lib/mcp-links.ts"

test("cloud scopes accept only the intended resource format and round trip on edit", () => {
  for (const [provider, id, invalid] of [
    ["azure-cosmos-db", "inventory.v1", "account/inventory"],
    ["google-bigquery", "demo-project.sales.orders", "sales.orders"],
    ["snowflake", "ANALYTICS.PUBLIC.ORDERS", "ANALYTICS.PUBLIC.*"],
    ["databricks", "main.sales.orders", "main.sales.orders;"],
    ["mongodb-atlas", "0123456789abcdef01234567/Cluster0", "Cluster0"],
    ["neon", "quiet-river-12345678", "project?readonly=false"],
    ["confluent-cloud", "env-abc12/lkc-xyz34", "env-abc12/other"],
  ]) {
    assert.deepEqual(readItems(provider, itemLink(id, "")), {resources:[id], problems:[], site:null})
    assert.equal(readItems(provider, invalid).problems.length, 1)
  }
  assert.equal(readItems("neon", "project-a,project-b").problems.length, 1)
})

test("an Atlassian site is understood however it's written", () => {
  for (const given of ["example.atlassian.net", "example.atlassian.com", "https://Example.atlassian.net/jira/your-work", "example", " example.atlassian.net/ "]) {
    assert.equal(atlassianSite(given), "example.atlassian.net", given)
  }
  for (const given of ["", "atlassian.net", "www.atlassian.com", "example.org", "example.atlassian.net.example.org", "a b"]) assert.equal(atlassianSite(given), null, given)
})

test("links from the browser become issues and pages", () => {
  const read = readItems(
    "atlassian",
    `https://example.atlassian.net/browse/OPS-12
     https://example.atlassian.net/jira/software/projects/OPS/boards/1?selectedIssue=OPS-13
     https://example.atlassian.net/jira/software/c/projects/OPS/issues/OPS-14
     https://example.atlassian.net/wiki/spaces/OPS/pages/425985/INC-1042+recovery
     https://example.atlassian.net/wiki/spaces/OPS/pages/edit-v2/425986
     https://example.atlassian.net/wiki/pages/viewpage.action?pageId=425987
     ops-15 425985`,
  )
  assert.deepEqual(read, {
    resources: ["jira:OPS-12", "jira:OPS-13", "jira:OPS-14", "confluence:425985", "confluence:425986", "confluence:425987", "jira:OPS-15"],
    problems: [],
    site: "example.atlassian.net",
  })
})

test("what can't be read is said, not dropped", () => {
  const read = readItems("atlassian", "https://example.atlassian.net/wiki/x/AbCd https://example.atlassian.net/jira https://other.atlassian.net/browse/A1-1 https://example.atlassian.net/browse/OPS-1 https://example.org/browse/OPS-1")
  assert.deepEqual(read.resources, ["jira:A1-1"])
  assert.equal(read.problems.length, 4)
  assert.match(read.problems[0], /short link/)
  assert.match(read.problems[2], /another site/)
})

test("the other providers' links", () => {
  assert.deepEqual(readItems("stripe", "https://dashboard.stripe.com/acct_1/test/invoices/in_a1 in_b2").resources, ["sandbox:in_a1", "sandbox:in_b2"])
  assert.deepEqual(readItems("stripe", "https://dashboard.stripe.com/invoices/in_live").resources, [])
  assert.deepEqual(readItems("notion", "https://www.notion.so/team/Plan-0123456789abcdef0123456789abcdef?pvs=4").resources, ["0123456789abcdef0123456789abcdef"])
  assert.deepEqual(readItems("linear", "https://linear.app/team/issue/ENG-12/fix-it eng-13").resources, ["ENG-12", "ENG-13"])
  assert.deepEqual(readItems("supabase", "https://supabase.com/dashboard/project/abcdefghijklmnopqrst/editor").resources, ["development:abcdefghijklmnopqrst"])
  assert.deepEqual(readItems("sentry", "example-org/web/WEB-12").resources, ["example-org/web/WEB-12"])
})

test("saving again keeps the cloud ID and a pinned space, and a new site drops them", () => {
  const before = ["site:example.atlassian.net", "cloud:c", "jira:OPS-12", "confluence:1/22"]
  const pasted = readItems("atlassian", before.slice(2).map((r) => itemLink(r, "example.atlassian.net")).join("\n"))
  assert.deepEqual(atlassianResources("example.atlassian.net", pasted.resources, before), before)
  assert.deepEqual(atlassianResources("other.atlassian.net", ["confluence:22"], before), ["site:other.atlassian.net", "confluence:22"])
  assert.equal(itemName("confluence:1/22"), "page 22")
  assert.equal(itemName("sandbox:in_a"), "in_a")
})

test("board and space links include future work without expanding individual links", () => {
  const board = "https://hexdb.atlassian.net/jira/software/projects/KAN/boards/2"
  const space = "https://hexdb.atlassian.net/wiki/spaces/HexDB/overview"
  const parse = (...fields) => readItems("atlassian", accessText(...fields))
  assert.deepEqual(parse(board,space,"KAN-7 425985"), { site: "hexdb.atlassian.net", resources: ["board:2","space:HexDB","jira:KAN-7","confluence:425985"], problems: [] })
  assert.deepEqual(parse("2 2","HexDB 294916","").resources, ["board:2","space:HexDB","space:294916"])
  assert.equal(parse(board, space.replace("hexdb.","other."), "").problems.length, 1)
  assert.equal(parse(board+"?selectedIssue=KAN-13", space.replace("overview","pages/123/Guide"), board).problems.length, 3)
  assert.equal(parse("0 4294967296", "0", "").problems.length, 3)
})
