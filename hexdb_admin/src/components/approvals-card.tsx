import { useCallback, useEffect, useState } from "react"
import { IconAlertTriangle, IconLoader2 } from "@tabler/icons-react"
import { toast } from "@/lib/toast"

import { ConfirmDialog } from "@/components/confirm-dialog"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Checkbox } from "@/components/ui/checkbox"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { api, errorMessage, type ApprovalRules } from "@/lib/api"

/** One files tessellation's row, as typed. Blank reviewers or count: the default's. */
interface Row {
  enabled: boolean
  reviewers: string
  required: string
}

const emails = (text: string) => text.split(/[\s,;]+/).map((e) => e.trim()).filter(Boolean)

/** File approvals: which files tessellations review uploads, who reviews them, and how many approvals they need. */
export function ApprovalsCard({ readOnly }: { readOnly: boolean }) {
  const [saved, setSaved] = useState<ApprovalRules | null>(null)
  const [email, setEmail] = useState(true)
  const [tessellations, setTessellations] = useState<string[]>([])
  const [reviewers, setReviewers] = useState("")
  const [required, setRequired] = useState("1")
  const [rows, setRows] = useState<Record<string, Row>>({})
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [turningOff, setTurningOff] = useState<{ tess: string; pending: number }[] | null>(null)

  const show = useCallback((rules: ApprovalRules, files: string[]) => {
    setSaved(rules)
    setReviewers(rules.default.reviewers.join(", "))
    setRequired(String(rules.default.required))
    const next: Record<string, Row> = {}
    for (const tess of files) {
      const r = rules.tessellations[tess]
      next[tess] = { enabled: !!r?.enabled, reviewers: r?.reviewers?.join(", ") ?? "", required: r?.required !== undefined ? String(r.required) : "" }
    }
    setRows(next)
  }, [])

  const load = useCallback(async () => {
    const [{ rules, email }, all] = await Promise.all([api.approvalRules(), api.tessellations()])
    const files = all.filter((t) => t.kind === "files").map((t) => t.name)
    setEmail(email)
    setTessellations(files)
    show(rules, files)
  }, [show])

  useEffect(() => {
    load().catch((e) => setError(errorMessage(e)))
  }, [load])

  const build = (): ApprovalRules | null => {
    const count = (text: string) => {
      const n = Number(text)
      return Number.isInteger(n) && n >= 1 && n <= 50 ? n : null
    }
    const defaultRequired = count(required)
    if (defaultRequired === null) {
      toast.error("Approvals required is 1 to 50.")
      return null
    }
    const out: ApprovalRules = { default: { reviewers: emails(reviewers), required: defaultRequired }, tessellations: {} }
    for (const [tess, row] of Object.entries(rows)) {
      const own = row.required.trim() ? count(row.required) : undefined
      if (own === null) {
        toast.error(`${tess}: approvals required is 1 to 50, or blank for the default.`)
        return null
      }
      out.tessellations[tess] = { enabled: row.enabled, ...(row.reviewers.trim() ? { reviewers: emails(row.reviewers) } : {}), ...(own !== undefined ? { required: own } : {}) }
    }
    return out
  }

  const save = async (rules: ApprovalRules) => {
    setBusy(true)
    try {
      const result = await api.saveApprovalRules(rules)
      setEmail(result.email)
      show(result.rules, tessellations)
      toast.success("File approvals saved.")
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      setBusy(false)
    }
  }

  const trySave = async () => {
    const rules = build()
    if (!rules) return
    // Turning approvals off leaves pending submissions pending: say how many first.
    const off = Object.keys(rows).filter((t) => saved?.tessellations[t]?.enabled && !rows[t].enabled)
    if (off.length) {
      setBusy(true)
      try {
        const counts = await Promise.all(off.map(async (tess) => ({ tess, pending: (await api.approvals({ status: "pending", tessellation: tess })).length })))
        if (counts.some((c) => c.pending > 0)) {
          setTurningOff(counts)
          return
        }
      } catch (e) {
        toast.error(errorMessage(e))
        return
      } finally {
        setBusy(false)
      }
    }
    await save(rules)
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle>File approvals</CardTitle>
        <CardDescription>
          With approvals on for a files tessellation, every upload to it, administrators' included, waits under Files, Approvals until it has the
          approvals it needs and no open thread. An uploader can't approve their own file, and one decline declines it. Reviewers are lattice users,
          by email address. Off by default; existing files stay live.
        </CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        {error && <p className="text-destructive text-sm">{error}</p>}
        {!email && (
          <p className="flex items-center gap-2 text-sm text-amber-600 dark:text-amber-400">
            <IconAlertTriangle className="size-4 shrink-0" /> Outbound email isn't set up (the Email section), so reviewers and uploaders aren't
            emailed. Files, Approvals still lists what's waiting.
          </p>
        )}
        <fieldset disabled={readOnly || busy || !saved} className="grid gap-4">
          <div className="grid gap-3 sm:grid-cols-[1fr_10rem]">
            <div className="grid gap-1.5">
              <Label htmlFor="approval-reviewers">Default reviewers</Label>
              <Input id="approval-reviewers" value={reviewers} onChange={(e) => setReviewers(e.target.value)} placeholder="ana@example.com, raj@example.com" />
            </div>
            <div className="grid gap-1.5">
              <Label htmlFor="approval-required">Approvals required</Label>
              <Input id="approval-required" type="number" min={1} max={50} value={required} onChange={(e) => setRequired(e.target.value)} />
            </div>
          </div>
          {tessellations.length === 0 ? (
            <p className="text-muted-foreground text-sm">There are no files tessellations yet.</p>
          ) : (
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Tessellation</TableHead>
                  <TableHead>Approvals</TableHead>
                  <TableHead>Own reviewers (blank: the default)</TableHead>
                  <TableHead className="w-32">Own count</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {tessellations.map((tess) => {
                  const row = rows[tess] ?? { enabled: false, reviewers: "", required: "" }
                  const set = (patch: Partial<Row>) => setRows({ ...rows, [tess]: { ...row, ...patch } })
                  return (
                    <TableRow key={tess}>
                      <TableCell className="font-medium">{tess}</TableCell>
                      <TableCell>
                        <label className="flex items-center gap-2 text-sm">
                          <Checkbox checked={row.enabled} onCheckedChange={(v) => set({ enabled: v === true })} aria-label={`Approvals for ${tess}`} />
                          {row.enabled ? "On" : "Off"}
                        </label>
                      </TableCell>
                      <TableCell>
                        <Input className="h-8" value={row.reviewers} onChange={(e) => set({ reviewers: e.target.value })} aria-label={`${tess} reviewers`} />
                      </TableCell>
                      <TableCell>
                        <Input className="h-8" type="number" min={1} max={50} value={row.required} onChange={(e) => set({ required: e.target.value })} aria-label={`${tess} approvals required`} />
                      </TableCell>
                    </TableRow>
                  )
                })}
              </TableBody>
            </Table>
          )}
          {!readOnly && (
            <Button className="w-fit" onClick={() => void trySave()}>
              {busy && <IconLoader2 className="animate-spin" />} Save file approvals
            </Button>
          )}
        </fieldset>
      </CardContent>
      <ConfirmDialog
        open={turningOff !== null}
        onOpenChange={(o) => !o && setTurningOff(null)}
        title="Turn approvals off?"
        description={`${(turningOff ?? [])
          .filter((c) => c.pending > 0)
          .map((c) => `${c.tess}: ${c.pending} upload(s) waiting`)
          .join("; ")}. They stay pending and can still be approved or declined under Files, Approvals. New uploads go live at once.`}
        confirmLabel="Turn off"
        onConfirm={async () => {
          const rules = build()
          if (rules) await save(rules)
        }}
      />
    </Card>
  )
}
