import { useEffect, useState } from "react"
import { IconAlertTriangle, IconCircleCheck, IconCopy, IconLoader2 } from "@tabler/icons-react"

import { Switch } from "@/components/settings/setting-row"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { api, errorMessage, type ScanStatus } from "@/lib/api"
import { href, linkHandler } from "@/lib/router"
import { toast } from "@/lib/toast"
import { cn } from "@/lib/utils"

const RUN = "docker run -d --name clamav --restart unless-stopped -p 127.0.0.1:3310:3310 ghcr.io/dreaminhex/hexdb-clamav:1.5"
const MANUAL = "https://github.com/dreaminhex/hexdb/blob/main/MANUAL.md#malware-scanning"

/** "ClamAV 1.5.1/27860/Tue Dec 29 07:24:17 2026" in words. */
function describe(version: string): string {
  const [name, , date] = version.split("/")
  return date ? `${name}, virus list from ${date.replace(/\s+/g, " ").replace(/ \d\d:\d\d:\d\d/, "")}` : name
}

/**
 * Malware scanning in one place: whether it's working, the ClamAV address with a test, and how to
 * get a ClamAV. Saves files.scanning and files.clamav_address.
 */
export function ScannerCard({ scan, scanning, address, readOnly, onSaved }: { scan: ScanStatus | null | undefined; scanning: boolean; address: string; readOnly: boolean; onSaved: () => Promise<void> }) {
  const [typed, setTyped] = useState(address)
  const [busy, setBusy] = useState<"test" | "save" | null>(null)
  const [result, setResult] = useState<{ ok: boolean; text: string } | null>(null)
  useEffect(() => setTyped(address), [address])

  const clam = scan?.engines.find((e) => e.engine === "ClamAV")
  const state = !scan
    ? { tone: "bad", text: "Malware scanning is turned off in this server's config file." }
    : !scanning
      ? { tone: "bad", text: "Scanning is off. Uploads are stored without being checked." }
      : clam && !clam.reachable
        ? { tone: "bad", text: "ClamAV isn't answering, so uploads are on hold until it does." }
        : clam
          ? { tone: "good", text: `Every upload is checked. ${describe(clam.version ?? "ClamAV")}.` }
          : { tone: "warn", text: "Only basic checks are running. Add ClamAV to catch real viruses." }

  const save = async (changes: Record<string, unknown>, done: string) => {
    setBusy("save")
    try {
      await api.saveConfig(changes, { comment: "Malware scanning" })
      await onSaved()
      toast.success(done)
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      setBusy(null)
    }
  }
  const test = async (): Promise<boolean> => {
    setBusy("test")
    setResult(null)
    try {
      const r = await api.testScanner(typed.trim())
      setResult(r.ok ? { ok: true, text: `It works. ${describe(r.version ?? "ClamAV")}.` } : { ok: false, text: `Nothing answered at ${typed.trim() || "that address"}. Check that ClamAV is running there and that this server can reach it.` })
      return r.ok
    } catch (e) {
      setResult({ ok: false, text: errorMessage(e) })
      return false
    } finally {
      setBusy(null)
    }
  }
  const saveAddress = async () => {
    const value = typed.trim()
    // An address that doesn't answer would put every upload on hold, so it's tried first.
    if (value && !(await test())) return
    await save({ "files.clamav_address": value || null }, value ? "ClamAV is set up." : "ClamAV address removed.")
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle>Malware scanning (ClamAV)</CardTitle>
        <CardDescription>Checks every file for viruses before it's stored. Files that fail go to <a className="underline underline-offset-2" href={href("/quarantine")} onClick={linkHandler("/quarantine")}>Quarantine</a>.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-5">
        <p
          role="status"
          className={cn(
            "flex items-start gap-2 rounded-md border px-3 py-2.5 text-sm",
            state.tone === "good" ? "border-status-good/40 bg-status-good/10" : "border-amber-500/40 bg-amber-500/10",
          )}
        >
          {state.tone === "good" ? <IconCircleCheck className="text-status-good size-5 shrink-0" /> : <IconAlertTriangle className="size-5 shrink-0 text-amber-600 dark:text-amber-400" />}
          {state.text}
        </p>
        {scan && (
          <div className="flex items-center justify-between gap-4">
            <span className="text-sm font-medium">Scan uploads for malware</span>
            <div className="flex items-center gap-2 text-sm">
              <span className="text-muted-foreground">{scanning ? "On" : "Off"}</span>
              <Switch checked={scanning} label="Scan uploads for malware" disabled={readOnly || busy !== null} onChange={(v) => void save({ "files.scanning": v }, v ? "Scanning is on." : "Scanning is off.")} />
            </div>
          </div>
        )}
        {scan && scanning && (
          <div className="grid gap-2">
            <Label htmlFor="clamav-address">ClamAV address</Label>
            <p className="text-muted-foreground text-sm">The server ClamAV runs on, such as <code>scanner.internal</code>. The port is 3310 unless you add another.</p>
            <div className="flex flex-wrap gap-2">
              <Input
                id="clamav-address"
                className="min-w-56 flex-1"
                placeholder={clam ? "Found on this server" : "scanner.internal"}
                value={typed}
                disabled={readOnly}
                onChange={(e) => {
                  setTyped(e.target.value)
                  setResult(null)
                }}
              />
              {!readOnly && (
                <>
                  <Button variant="outline" onClick={() => void test()} disabled={busy !== null || (!typed.trim() && !clam)}>
                    {busy === "test" && <IconLoader2 className="animate-spin" />} Test
                  </Button>
                  <Button onClick={() => void saveAddress()} disabled={busy !== null || typed.trim() === address}>
                    {busy === "save" && <IconLoader2 className="animate-spin" />} Save
                  </Button>
                </>
              )}
            </div>
            {result && (
              <p role="alert" className={cn("text-sm", result.ok ? "text-status-good" : "text-destructive")}>
                {result.text}
              </p>
            )}
          </div>
        )}
        {scan && scanning && !clam && !readOnly && (
          <details className="rounded-md border px-3 py-2.5 text-sm" open>
            <summary className="cursor-pointer font-medium">I don't have ClamAV yet</summary>
            <ol className="text-muted-foreground mt-2 grid list-decimal gap-2 pl-5">
              <li>
                On this server, run this. It's free, and needs 3 to 4 GB of memory.
                <div className="bg-muted text-foreground mt-1.5 flex items-center gap-2 rounded-md px-3 py-2">
                  <code className="min-w-0 flex-1 text-xs break-all">{RUN}</code>
                  <Button
                    variant="ghost"
                    size="icon"
                    className="size-7 shrink-0"
                    aria-label="Copy the command"
                    onClick={() => navigator.clipboard.writeText(RUN).then(() => toast.success("Copied."), () => toast.error("Couldn't copy. Select the text instead."))}
                  >
                    <IconCopy />
                  </Button>
                </div>
              </li>
              <li>Wait two minutes while it loads its virus list.</li>
              <li>
                Type <code>127.0.0.1</code> above and choose Save.
              </li>
            </ol>
            <p className="text-muted-foreground mt-2">
              Does HexDB itself run in Docker, or on more than one server? Those need a different address: see{" "}
              <a className="underline underline-offset-2" href={MANUAL} target="_blank" rel="noopener noreferrer">
                the guide
              </a>
              , which also covers files over 25 MB.
            </p>
          </details>
        )}
      </CardContent>
    </Card>
  )
}
