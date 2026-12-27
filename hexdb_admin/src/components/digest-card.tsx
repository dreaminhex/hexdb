import { useCallback, useEffect, useState } from "react"
import { IconLoader2, IconMail } from "@tabler/icons-react"
import { toast } from "@/lib/toast"

import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Checkbox } from "@/components/ui/checkbox"
import { api, errorMessage } from "@/lib/api"

/** The daily digest email (security.digest.*). */
export function DigestCard({ readOnly }: { readOnly: boolean }) {
  const [enabled, setEnabled] = useState(false)
  const [hour, setHour] = useState("7")
  const [recipients, setRecipients] = useState("")
  const [tables, setTables] = useState("")
  const [loaded, setLoaded] = useState(false)
  const [busy, setBusy] = useState<"save" | "send" | null>(null)

  const load = useCallback(async () => {
    const config = await api.config()
    const v = config.lattice
    setEnabled(v["security.digest.enabled"] === true)
    setHour(String(typeof v["security.digest.hour"] === "number" ? v["security.digest.hour"] : 7))
    setRecipients(typeof v["security.digest.recipients"] === "string" ? v["security.digest.recipients"] : "")
    setTables(typeof v["security.digest.tables"] === "string" ? v["security.digest.tables"] : "")
    setLoaded(true)
  }, [])

  useEffect(() => {
    load().catch((e) => toast.error(errorMessage(e)))
  }, [load])

  const save = async () => {
    const h = Number(hour)
    if (!Number.isInteger(h) || h < 0 || h > 23) {
      toast.error("The hour is 0 to 23 (UTC).")
      return
    }
    setBusy("save")
    try {
      await api.saveConfig({ "security.digest.enabled": enabled, "security.digest.hour": h, "security.digest.recipients": recipients.trim(), "security.digest.tables": tables.trim() }, { comment: "Daily digest" })
      toast.success("Daily digest saved.")
      await load()
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      setBusy(null)
    }
  }

  const send = async () => {
    setBusy("send")
    try {
      await api.sendDigest()
      toast.success("Digest sent.")
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      setBusy(null)
    }
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle className="flex items-center gap-2">
          <IconMail className="text-muted-foreground size-5" /> Daily digest
        </CardTitle>
        <CardDescription>
          An email each day with the last 24 hours: sign-ins with where and what they came from, the programs that connected, failed sign-ins, administrative changes, deletes, reads, the audit trail's integrity and the latest security review. Needs outbound email.
        </CardDescription>
      </CardHeader>
      <CardContent className="flex flex-col gap-3 text-sm">
        <div className="flex items-center gap-2">
          <Checkbox id="digest-enabled" checked={enabled} onCheckedChange={(v) => setEnabled(v === true)} disabled={!loaded || readOnly} />
          <Label htmlFor="digest-enabled">Send it every day</Label>
        </div>
        <div className="grid gap-2 sm:grid-cols-[8rem_1fr]">
          <div className="flex flex-col gap-1">
            <Label htmlFor="digest-hour" className="text-xs">
              Hour (UTC)
            </Label>
            <Input id="digest-hour" className="h-8" value={hour} onChange={(e) => setHour(e.target.value)} disabled={!loaded || readOnly} />
          </div>
          <div className="flex flex-col gap-1">
            <Label htmlFor="digest-to" className="text-xs">
              Recipients (empty: every administrator with an email address)
            </Label>
            <Input id="digest-to" className="h-8" placeholder="security@example.com, ops@example.com" value={recipients} onChange={(e) => setRecipients(e.target.value)} disabled={!loaded || readOnly} />
          </div>
        </div>
        <div className="flex flex-col gap-1">
          <Label htmlFor="digest-tables" className="text-xs">
            Tessellation with tables of your own to include (optional)
          </Label>
          <Input id="digest-tables" className="h-8" placeholder="daily_report" value={tables} onChange={(e) => setTables(e.target.value)} disabled={!loaded || readOnly} />
        </div>
        {!readOnly && (
          <div className="flex gap-2">
            <Button size="sm" onClick={() => void save()} disabled={!loaded || busy !== null}>
              {busy === "save" && <IconLoader2 className="animate-spin" />} Save
            </Button>
            <Button size="sm" variant="outline" onClick={() => void send()} disabled={!loaded || busy !== null}>
              {busy === "send" ? <IconLoader2 className="animate-spin" /> : <IconMail />} Send one now
            </Button>
          </div>
        )}
      </CardContent>
    </Card>
  )
}
