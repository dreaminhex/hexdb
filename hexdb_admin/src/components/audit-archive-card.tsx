import { useCallback, useEffect, useState } from "react"
import { IconAlertTriangle, IconExternalLink, IconKey, IconLoader2, IconShieldLock } from "@tabler/icons-react"
import { toast } from "@/lib/toast"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardAction, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { api, errorMessage, type AuditArchive, type SecretInfo } from "@/lib/api"

type Provider = { id: string; name: string; note: string; guide?: string; endpoint: string; regionHint: string }

/** The stores the archive supports: each must offer Object Lock in compliance mode. */
const PROVIDERS: Provider[] = [
  {
    id: "aws",
    name: "AWS S3 (recommended)",
    note: "Object Lock's reference implementation, assessed for SEC 17a-4, in every region.",
    guide: "https://docs.aws.amazon.com/AmazonS3/latest/userguide/object-lock-configure.html",
    endpoint: "https://s3.us-east-1.amazonaws.com",
    regionHint: "us-east-1",
  },
  {
    id: "backblaze",
    name: "Backblaze B2",
    note: "Compliance-mode Object Lock, assessed the same way, at a lower price.",
    guide: "https://www.backblaze.com/docs/cloud-storage-object-lock",
    endpoint: "https://s3.us-west-004.backblazeb2.com",
    regionHint: "us-west-004",
  },
  {
    id: "wasabi",
    name: "Wasabi",
    note: "Compliance-mode Object Lock, no fees for reading data back.",
    guide: "https://docs.wasabi.com/docs/object-locking-enable",
    endpoint: "https://s3.wasabisys.com",
    regionHint: "us-east-1",
  },
  {
    id: "other",
    name: "Another S3-compatible store",
    note: "MinIO or another store you run, if it offers Object Lock in compliance mode.",
    endpoint: "https://",
    regionHint: "us-east-1",
  },
  { id: "none", name: "None", note: "", endpoint: "", regionHint: "" },
]

const FIELDS = [
  { key: "security.audit_archive.endpoint", label: "Endpoint" },
  { key: "security.audit_archive.bucket", label: "Bucket" },
  { key: "security.audit_archive.region", label: "Region" },
  { key: "security.audit_archive.prefix", label: "Folder (empty: the lattice's name)" },
  { key: "security.audit_archive.access_key_id", label: "Access key ID" },
  { key: "security.audit_archive.secret_access_key", label: "Secret access key", secret: true },
]

function isSecretInfo(v: unknown): v is SecretInfo {
  return typeof v === "object" && v !== null && (v as SecretInfo).set === true
}

/** The audit trail's write-once copy outside the lattice (security.audit_archive.*). */
export function AuditArchiveCard({ readOnly }: { readOnly: boolean }) {
  const [values, setValues] = useState<Record<string, unknown>>({})
  const [draft, setDraft] = useState<Record<string, string | null>>({})
  const [status, setStatus] = useState<AuditArchive | null>(null)
  const [loaded, setLoaded] = useState(false)
  const [saving, setSaving] = useState(false)
  const [confirmNone, setConfirmNone] = useState(false)

  const load = useCallback(async () => {
    const [config, archive] = await Promise.all([api.config(), api.auditArchive()])
    setValues(config.lattice)
    setStatus(archive)
    setDraft({})
    setConfirmNone(false)
    setLoaded(true)
  }, [])

  useEffect(() => {
    load().catch((e) => toast.error(errorMessage(e)))
  }, [load])

  const text = (key: string) => {
    if (key in draft) return draft[key] ?? ""
    const v = values[key]
    return typeof v === "string" ? v : ""
  }
  const set = (key: string, value: string | null | undefined) =>
    setDraft((d) => {
      const next = { ...d }
      if (value === undefined) delete next[key]
      else next[key] = value
      return next
    })

  const providerId = text("security.audit_archive.provider") || "none"
  const provider = PROVIDERS.find((p) => p.id === providerId) ?? PROVIDERS[PROVIDERS.length - 1]
  const savedNone = (typeof values["security.audit_archive.provider"] === "string" ? values["security.audit_archive.provider"] : "none") === "none"
  const choosingNone = providerId === "none" && !savedNone
  const changed = Object.keys(draft).length > 0

  const choose = (id: string) => {
    set("security.audit_archive.provider", id)
    const p = PROVIDERS.find((x) => x.id === id)
    // Suggest the provider's endpoint when none is set yet.
    if (p && p.endpoint && !text("security.audit_archive.endpoint")) set("security.audit_archive.endpoint", p.endpoint)
  }

  const save = async () => {
    if (choosingNone && !confirmNone) {
      toast.error("Confirm that you understand what turning the archive off means.")
      return
    }
    const changes: Record<string, unknown> = {}
    for (const [key, value] of Object.entries(draft)) changes[key] = typeof value === "string" ? value.trim() : value
    setSaving(true)
    try {
      await api.saveConfig(changes, { comment: "Audit archive" })
      if (providerId !== "none") {
        try {
          const { object_lock } = await api.checkAuditArchive()
          toast.success(`Audit archive saved and checked: Object Lock in ${object_lock}.`)
        } catch (e) {
          toast.error(errorMessage(e))
        }
      } else {
        toast.success("Audit archive turned off.")
      }
      await load()
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      setSaving(false)
    }
  }

  const shipping = status?.enabled ? status.status : undefined
  return (
    <Card>
      <CardHeader>
        <CardTitle className="flex items-center gap-2">
          <IconShieldLock className="text-muted-foreground size-5" /> Audit archive
        </CardTitle>
        <CardDescription>
          A write-once copy of the audit trail outside the lattice. Once shipped, no one can delete or change it, not even someone who takes over every hex. Bring a bucket with Object Lock in compliance mode; HexDB never creates one.
        </CardDescription>
        <CardAction>
          {status?.enabled ? (
            shipping?.failing_since ? (
              <Badge variant="outline" className="gap-1">
                <IconAlertTriangle className="text-status-warning size-3.5" /> Failing
              </Badge>
            ) : (
              <Badge variant="outline" className="text-status-good">On</Badge>
            )
          ) : (
            <Badge variant="outline" className="gap-1">
              <IconAlertTriangle className="text-status-warning size-3.5" /> Off
            </Badge>
          )}
        </CardAction>
      </CardHeader>
      <CardContent className="flex flex-col gap-4 text-sm">
        {shipping?.last_error && <p className="text-amber-600 dark:text-amber-400">{shipping.last_error}</p>}
        {status?.enabled && shipping?.object_lock && <p className="text-muted-foreground text-xs">Bucket checked: Object Lock in {shipping.object_lock}.</p>}
        <div className="flex flex-col gap-1">
          <Label className="text-xs">Provider</Label>
          <Select value={providerId} onValueChange={choose} disabled={!loaded || readOnly}>
            <SelectTrigger className="h-8 w-72" aria-label="Archive provider">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {PROVIDERS.map((p) => (
                <SelectItem key={p.id} value={p.id}>
                  {p.name}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
        {provider.id === "none" ? (
          <div className="flex flex-col gap-2 rounded-md border border-amber-500/40 p-3">
            <p className="flex items-start gap-2 text-amber-600 dark:text-amber-400">
              <IconAlertTriangle className="mt-0.5 size-4 shrink-0" /> Without an archive, the audit trail lives only inside the lattice.
            </p>
            <p className="text-muted-foreground text-xs">
              The hash chain still shows when events are removed or changed, but someone who controls the lattice (a stolen administrator account with access to the servers, or the storage key) can delete the whole trail, chain included, and no copy remains anywhere to show what they did.
            </p>
            {choosingNone && (
              <label className="flex items-center gap-2 text-xs">
                <input type="checkbox" checked={confirmNone} onChange={(e) => setConfirmNone(e.target.checked)} /> I understand: turn the archive off.
              </label>
            )}
          </div>
        ) : (
          <>
            <p className="text-muted-foreground text-xs">
              {provider.note}{" "}
              {provider.guide && (
                <a href={provider.guide} target="_blank" rel="noreferrer" className="inline-flex items-center gap-1 underline">
                  How to create a bucket with Object Lock <IconExternalLink className="size-3" />
                </a>
              )}
            </p>
            <p className="text-muted-foreground text-xs">
              Create the bucket with Object Lock on, and a default retention in <strong>compliance</strong> mode of at least the audit retention. Give HexDB credentials that can only put objects and read the bucket's Object Lock configuration (for S3: <code>s3:PutObject</code> on the folder and <code>s3:GetBucketObjectLockConfiguration</code>), with no read, list or delete, so the lattice can't touch its own archive.
            </p>
            <div className="grid gap-2 sm:grid-cols-2">
              {FIELDS.map((field) => (
                <div key={field.key} className="flex flex-col gap-1">
                  <Label htmlFor={field.key} className="text-xs">
                    {field.label}
                    {field.secret && (isSecretInfo(values[field.key]) ? <span className="text-muted-foreground ml-2 inline-flex items-center gap-1 font-normal"><IconKey className="size-3" /> set</span> : <span className="text-muted-foreground ml-2 font-normal">not set</span>)}
                  </Label>
                  <Input
                    id={field.key}
                    type={field.secret ? "password" : "text"}
                    autoComplete={field.secret ? "new-password" : "off"}
                    className="h-8 text-xs"
                    placeholder={field.secret ? (isSecretInfo(values[field.key]) ? "Replace…" : "Enter…") : field.key.endsWith("region") ? provider.regionHint : undefined}
                    value={field.secret ? (typeof draft[field.key] === "string" ? (draft[field.key] as string) : "") : text(field.key)}
                    onChange={(e) => set(field.key, field.secret && e.target.value === "" ? undefined : e.target.value)}
                    disabled={!loaded || readOnly}
                  />
                </div>
              ))}
            </div>
          </>
        )}
        {!readOnly && (
          <div className="flex gap-2">
            <Button size="sm" onClick={() => void save()} disabled={!loaded || saving || !changed || (choosingNone && !confirmNone)}>
              {saving && <IconLoader2 className="animate-spin" />} {provider.id === "none" ? "Save" : "Save and check the bucket"}
            </Button>
          </div>
        )}
      </CardContent>
    </Card>
  )
}
