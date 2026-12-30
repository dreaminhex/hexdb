import { useState } from "react"
import { IconAlertTriangle, IconLoader2, IconPlayerPlay, IconShieldCheck } from "@tabler/icons-react"
import { toast } from "@/lib/toast"

import { SettingsLink } from "@/components/settings-link"
import { HowItWorks } from "@/components/how-it-works"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { usePoll } from "@/hooks/use-poll"
import { api, errorMessage, type SecurityReview } from "@/lib/api"
import { cn } from "@/lib/utils"

const SEVERITY_STYLE: Record<string, string> = {
  none: "text-status-good",
  low: "text-muted-foreground",
  medium: "text-status-warning",
  high: "text-destructive",
  error: "text-destructive",
}

function when(ms: number): string {
  return new Date(ms).toLocaleString()
}

/** The AI's reviews of the audit trail, and running one now (administrators). */
export function SecurityReviewsPage() {
  const reviews = usePoll(() => api.securityReviews(), 30_000, [])
  const [running, setRunning] = useState(false)
  const [open, setOpen] = useState<string | null>(null)

  const runNow = async () => {
    setRunning(true)
    try {
      const review = await api.runSecurityReview()
      toast.success(review.error ? "The review couldn't finish; see below." : `Reviewed ${review.events} events: ${review.severity}.`)
      setOpen(review.id)
      await reviews.refresh()
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      setRunning(false)
    }
  }

  const data = reviews.data
  return (
    <div className="flex flex-1 flex-col gap-4 p-4 lg:p-6">
      <HowItWorks>
        The AI reads a summary of the audit trail (failed sign-ins, refused requests, users on new addresses, activity by hour, administrative changes) and
        says what looks like an attack or misuse, with the evidence. Findings of medium severity or worse are emailed and sent to the alert
        channels. It sees counts, logins and addresses,
        never your documents, and the review runs on the Oracle when the lattice has one.
      </HowItWorks>

      <div className="flex flex-wrap items-center gap-3">
        <Button size="sm" onClick={() => void runNow()} disabled={running || data?.ai === false}>
          {running ? <IconLoader2 className="animate-spin" /> : <IconPlayerPlay />} Review now
        </Button>
        <p className="text-muted-foreground text-sm">
          {data && !data.ai ? (
            <>
              This needs an AI provider. <SettingsLink topic="ai">Choose one</SettingsLink>
            </>
          ) : (
            <>
              {data?.next_due ? `Next one around ${when(data.next_due)}.` : "It doesn't run by itself yet."}{" "}
              {data && !data.email && data.alert_channels.length === 0 && "Nobody is told about findings. "}
              <SettingsLink topic="alerts">Change how often, and who is told</SettingsLink>
            </>
          )}
        </p>
      </div>

      {reviews.error && <p className="text-destructive text-sm">{reviews.error.message}</p>}
      {data?.reviews.length === 0 && (
        <p className="text-muted-foreground inline-flex items-center gap-2 text-sm">
          <IconShieldCheck className="size-4" /> No reviews yet.
        </p>
      )}
      <div className="flex flex-col gap-2">
        {data?.reviews.map((r: SecurityReview) => (
          <Card key={r.id} className="gap-2 py-3">
            <button type="button" className="flex w-full flex-wrap items-center gap-x-3 gap-y-1 px-4 text-left" onClick={() => setOpen(open === r.id ? null : r.id)} aria-expanded={open === r.id}>
              <Badge variant="outline" className={cn("gap-1 uppercase", SEVERITY_STYLE[r.severity])}>
                {r.severity !== "none" && <IconAlertTriangle className="size-3" />}
                {r.severity}
              </Badge>
              <span className="text-sm font-medium">{when(r.started)}</span>
              <span className="text-muted-foreground text-xs">
                {r.events} events since {when(r.window_from)} · {r.findings.length} finding{r.findings.length === 1 ? "" : "s"} · {r.trigger === "schedule" ? "scheduled" : `by ${r.trigger}`} · on {r.hex}
                {r.emailed_to.length > 0 && ` · emailed to ${r.emailed_to.length}`}
                {(r.alerts ?? []).some((a) => a.ok) && ` · sent to ${(r.alerts ?? []).filter((a) => a.ok).map((a) => a.channel).join(", ")}`}
              </span>
            </button>
            {open === r.id && (
              <div className="flex flex-col gap-2 px-4 text-sm">
                {r.error && <p className="text-destructive">{r.error}</p>}
                {r.summary && <p>{r.summary}</p>}
                {r.findings.map((f, i) => (
                  <div key={i} className="rounded-md border p-3">
                    <div className="flex items-center gap-2 font-medium">
                      <Badge variant="outline" className={cn("uppercase", SEVERITY_STYLE[f.severity])}>
                        {f.severity}
                      </Badge>
                      {f.title}
                    </div>
                    <p className="text-muted-foreground mt-1 text-xs">Evidence: {f.evidence}</p>
                    <p className="mt-1 text-xs">What to do: {f.recommendation}</p>
                  </div>
                ))}
                {r.email_error && <p className="text-status-warning text-xs">Not emailed: {r.email_error}</p>}
                {(r.alerts ?? [])
                  .filter((a) => !a.ok)
                  .map((a) => (
                    <p key={a.channel} className="text-status-warning text-xs">
                      Not sent to {a.channel}: {a.error}
                    </p>
                  ))}
                <p className="text-muted-foreground text-xs">
                  {r.model && `${r.model} · ${r.tokens} tokens · `}Check the evidence in the Audit Trail before acting on it.
                </p>
              </div>
            )}
          </Card>
        ))}
      </div>
    </div>
  )
}
