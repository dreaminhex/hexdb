import { useMemo, useState } from "react"
import { geoNaturalEarth1, geoPath } from "d3-geo"
import { feature } from "topojson-client"
import type { GeometryCollection, Topology } from "topojson-specification"
import countries110m from "world-atlas/countries-110m.json"
import { IconRefresh, IconWorld } from "@tabler/icons-react"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { api, type AccessEntry } from "@/lib/api"
import { usePoll } from "@/hooks/use-poll"

const WIDTH = 960
const HEIGHT = 470

/** The world's countries, projected once. */
function useWorld() {
  return useMemo(() => {
    const topology = countries110m as unknown as Topology<{ countries: GeometryCollection }>
    const land = feature(topology, topology.objects.countries)
    const projection = geoNaturalEarth1().fitSize([WIDTH, HEIGHT], land)
    return { paths: land.features.map((f) => geoPath(projection)(f) ?? ""), projection }
  }, [])
}

function place(e: AccessEntry): string {
  const l = e.location
  if (!l) return "unknown"
  if (l.country === "local") return "local network"
  return [l.city, l.region, l.country_name || l.country].filter(Boolean).join(", ")
}

function browser(e: AccessEntry): string {
  const b = [e.browser, e.browser_version?.split(".")[0]].filter(Boolean).join(" ")
  const os = [e.os, e.os_version].filter(Boolean).join(" ")
  return [b, os, e.device && e.device !== "desktop" ? e.device : ""].filter(Boolean).join(" · ") || e.user_agent || "unknown"
}

/** Sign-ins and new addresses: where they came from, on a map and in a table (administrators). */
export function AccessPage() {
  const [login, setLogin] = useState("")
  const [outcome, setOutcome] = useState("all")
  const [days, setDays] = useState("7")
  const since = useMemo(() => Date.now() - Number(days) * 86_400_000, [days])
  const state = usePoll(
    () => api.accessLog({ login: login.trim() || undefined, outcome: outcome === "all" ? undefined : outcome, since, limit: 1000 }),
    30_000,
    [login, outcome, since],
  )
  const { paths, projection } = useWorld()
  const entries = useMemo(() => state.data?.entries ?? [], [state.data])

  // One dot per place, sized by how many entries came from it; failures in amber.
  const dots = useMemo(() => {
    const byPlace = new Map<string, { x: number; y: number; ok: number; failed: number; label: string }>()
    for (const e of entries) {
      const l = e.location
      if (l?.latitude == null || l.longitude == null) continue
      const key = `${l.latitude},${l.longitude}`
      const xy = projection([l.longitude, l.latitude])
      if (!xy) continue
      const dot = byPlace.get(key) ?? { x: xy[0], y: xy[1], ok: 0, failed: 0, label: place(e) }
      if (e.outcome === "failed") dot.failed++
      else dot.ok++
      byPlace.set(key, dot)
    }
    return [...byPlace.values()]
  }, [entries, projection])

  // What's new for each user in this window: a country or network they hadn't used before in it.
  const firsts = useMemo(() => {
    const seen = new Set<string>()
    const out = new Set<number>()
    // Oldest first, so the first appearance is marked.
    for (const e of [...entries].reverse()) {
      const country = `${e.login}|c|${e.location?.country ?? ""}`
      const network = `${e.login}|n|${e.location?.asn ?? ""}`
      if ((!seen.has(country) && seen.size > 0) || (!seen.has(network) && seen.size > 0)) out.add(e.time)
      seen.add(country)
      seen.add(network)
    }
    return out
  }, [entries])

  const countries = useMemo(() => {
    const counts = new Map<string, number>()
    for (const e of entries) counts.set(e.location?.country_name || e.location?.country || "unknown", (counts.get(e.location?.country_name || e.location?.country || "unknown") ?? 0) + 1)
    return [...counts.entries()].sort((a, b) => b[1] - a[1]).slice(0, 12)
  }, [entries])

  return (
    <div className="flex flex-col gap-4 p-4 lg:p-6">
      <Card>
        <CardHeader>
          <CardTitle className="flex items-center gap-2">
            <IconWorld className="text-muted-foreground size-5" /> Where people sign in from
          </CardTitle>
          <CardDescription>
            Every sign-in, and each credential's first request of the day from a new address. Kept {state.data?.retention_days ?? 30} days. Locations are looked up on the hex; IP geolocation by{" "}
            <a href="https://db-ip.com" target="_blank" rel="noreferrer" className="underline">
              DB-IP
            </a>
            .
          </CardDescription>
        </CardHeader>
        <CardContent className="flex flex-col gap-4">
          <div className="flex flex-wrap items-center gap-2">
            <Input className="h-8 w-48" placeholder="Login" value={login} onChange={(e) => setLogin(e.target.value)} />
            <Select value={outcome} onValueChange={setOutcome}>
              <SelectTrigger className="h-8 w-36" aria-label="Outcome">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="all">All</SelectItem>
                <SelectItem value="ok">Succeeded</SelectItem>
                <SelectItem value="failed">Failed</SelectItem>
              </SelectContent>
            </Select>
            <Select value={days} onValueChange={setDays}>
              <SelectTrigger className="h-8 w-36" aria-label="Period">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="1">Last day</SelectItem>
                <SelectItem value="7">Last 7 days</SelectItem>
                <SelectItem value="30">Last 30 days</SelectItem>
                <SelectItem value="90">Last 90 days</SelectItem>
              </SelectContent>
            </Select>
            <Button size="sm" variant="ghost" onClick={() => state.refresh()}>
              <IconRefresh /> Refresh
            </Button>
            <span className="text-muted-foreground ml-auto text-xs">{state.data ? `${entries.length} of ${state.data.total}` : ""}</span>
          </div>
          <svg viewBox={`0 0 ${WIDTH} ${HEIGHT}`} className="bg-muted/30 w-full rounded-md" role="img" aria-label="Map of sign-in locations">
            {paths.map((d, i) => (
              <path key={i} d={d} className="fill-muted stroke-border" strokeWidth={0.5} />
            ))}
            {dots.map((dot, i) => (
              <circle key={i} cx={dot.x} cy={dot.y} r={Math.min(18, 3 + Math.sqrt(dot.ok + dot.failed) * 2)} className={dot.failed > dot.ok ? "fill-amber-500/60 stroke-amber-600" : "fill-primary/50 stroke-primary"} strokeWidth={1}>
                <title>{`${dot.label}: ${dot.ok} succeeded, ${dot.failed} failed`}</title>
              </circle>
            ))}
          </svg>
          {countries.length > 0 && (
            <div className="flex flex-wrap gap-2 text-xs">
              {countries.map(([name, n]) => (
                <Badge key={name} variant="outline">
                  {name}: {n}
                </Badge>
              ))}
            </div>
          )}
        </CardContent>
      </Card>
      <Card>
        <CardContent className="pt-6">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>When</TableHead>
                <TableHead>Login</TableHead>
                <TableHead>How</TableHead>
                <TableHead>Address</TableHead>
                <TableHead>Where</TableHead>
                <TableHead>Network</TableHead>
                <TableHead>Browser</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {entries.map((e, i) => (
                <TableRow key={`${e.time}-${i}`}>
                  <TableCell className="whitespace-nowrap text-xs">{new Date(e.time).toLocaleString()}</TableCell>
                  <TableCell className="text-xs">
                    {e.login}
                    {firsts.has(e.time) && (
                      <Badge variant="outline" className="text-status-warning ml-2" title="A country or network this login hadn't used before in this period">
                        new
                      </Badge>
                    )}
                  </TableCell>
                  <TableCell className="text-xs">
                    {e.outcome === "failed" ? <span className="text-amber-600 dark:text-amber-400" title={e.error}>failed {e.auth}</span> : e.reason === "sign_in" ? `signed in (${e.auth})` : `new address (${e.key ? `key ${e.key}` : e.auth})`}
                  </TableCell>
                  <TableCell className="font-mono text-xs">{e.ip}</TableCell>
                  <TableCell className="text-xs">{place(e)}</TableCell>
                  <TableCell className="text-xs">{e.location?.org ? `${e.location.org}${e.location.asn ? ` (AS${e.location.asn})` : ""}` : ""}</TableCell>
                  <TableCell className="max-w-64 truncate text-xs" title={e.user_agent}>
                    {browser(e)}
                  </TableCell>
                </TableRow>
              ))}
              {state.data && entries.length === 0 && (
                <TableRow>
                  <TableCell colSpan={7} className="text-muted-foreground text-center text-xs">
                    Nothing in this period.
                  </TableCell>
                </TableRow>
              )}
            </TableBody>
          </Table>
        </CardContent>
      </Card>
    </div>
  )
}
