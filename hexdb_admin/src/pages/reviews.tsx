import { useEffect, useState } from "react"
import { IconArrowBackUp, IconCheck, IconDownload, IconLoader2, IconMessage, IconX } from "@tabler/icons-react"
import { toast } from "@/lib/toast"

import { SettingsLink } from "@/components/settings-link"
import { HowItWorks } from "@/components/how-it-works"
import { ConfirmDialog } from "@/components/confirm-dialog"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { Textarea } from "@/components/ui/textarea"
import { usePoll } from "@/hooks/use-poll"
import { api, errorMessage, REVIEWS_CHANGED_EVENT, submissionContentUrl, type Submission, type SubmissionStatus } from "@/lib/api"
import { useAuth } from "@/lib/auth"
import { formatBytes, formatTimestamp } from "@/lib/format"
import { setQueryParam, useQueryParam } from "@/lib/router"
import { cn } from "@/lib/utils"

type View = "waiting" | "pending" | "all"

const VIEWS: { id: View; label: string }[] = [
  { id: "waiting", label: "Waiting for you" },
  { id: "pending", label: "Pending" },
  { id: "all", label: "All" },
]

const STATUS_LABELS: Record<SubmissionStatus, string> = {
  pending: "Pending",
  approved: "Approved",
  declined: "Declined",
  withdrawn: "Withdrawn",
  rolled_back: "Rolled back",
}

function StatusBadge({ status }: { status: SubmissionStatus }) {
  const variant = status === "approved" ? "default" : status === "declined" ? "destructive" : status === "pending" ? "secondary" : "outline"
  return <Badge variant={variant}>{STATUS_LABELS[status]}</Badge>
}

function changed() {
  window.dispatchEvent(new Event(REVIEWS_CHANGED_EVENT))
}

/** Uploads held for approval: those waiting for you, and every submission you take part in. */
export function ReviewsPage() {
  const { me } = useAuth()
  // ?id= opens one submission (the header's review bell links here).
  const idParam = useQueryParam("id")
  // Administrators see every pending upload first; reviewers, the ones waiting for them.
  const [view, setView] = useState<View>(idParam ? "all" : me?.is_admin ? "pending" : "waiting")
  const list = usePoll(() => api.approvals(view === "waiting" ? { waiting: true } : view === "pending" ? { status: "pending" } : {}), 30_000, [view])
  const [openId, setOpenIdState] = useState<string | null>(idParam)
  useEffect(() => {
    if (idParam) {
      setView("all")
      setOpenIdState(idParam)
    }
  }, [idParam])
  const setOpenId = (id: string | null) => {
    setOpenIdState(id)
    if (!id && idParam) setQueryParam("id", null)
  }
  const open = list.data?.find((s) => s.id === openId) ?? null

  return (
    <div className="flex flex-1 flex-col gap-4 p-4 lg:p-6">
      <HowItWorks>
        With approvals on for a files tessellation (<SettingsLink topic="files">turn them on in Settings</SettingsLink>), every upload waits here until its reviewers approve it and every
        thread on it is resolved. Until then it isn't in its tessellation: nobody can find, query or download it there. One decline declines it.
      </HowItWorks>
      <div className="flex flex-wrap gap-1.5">
        {VIEWS.map((v) => (
          <Button key={v.id} variant={view === v.id ? "default" : "outline"} size="sm" onClick={() => setView(v.id)}>
            {v.label}
          </Button>
        ))}
      </div>
      {list.error && <p className="text-destructive text-sm">{list.error.message}</p>}
      <Card className="p-0">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>File</TableHead>
              <TableHead>Uploaded</TableHead>
              <TableHead>Status</TableHead>
              <TableHead>Waiting on</TableHead>
              <TableHead className="text-right">Size</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {list.data?.length === 0 && (
              <TableRow>
                <TableCell colSpan={5} className="text-muted-foreground text-center text-sm">
                  {view === "waiting" ? "Nothing is waiting for you." : "No submissions."}
                </TableCell>
              </TableRow>
            )}
            {list.data?.map((s) => (
              <TableRow key={s.id} className="cursor-pointer" onClick={() => setOpenId(s.id)}>
                <TableCell>
                  <div className="font-medium break-all">{s.name}</div>
                  <div className="text-muted-foreground text-xs break-all">
                    {s.tessellation} · {s.path} · {s.base_version === null ? "new file" : `replaces version ${s.base_version}`}
                  </div>
                </TableCell>
                <TableCell className="text-xs">
                  <div>{s.uploaded_by}</div>
                  <div className="text-muted-foreground">{formatTimestamp(s.uploaded_at)}</div>
                </TableCell>
                <TableCell>
                  <StatusBadge status={s.status} />
                  <div className="text-muted-foreground mt-1 text-xs tabular-nums">
                    {s.approvals} of {s.required} approvals
                  </div>
                </TableCell>
                <TableCell className="text-muted-foreground max-w-64 text-xs">{s.status === "pending" ? s.waiting_on ?? "Going live" : "-"}</TableCell>
                <TableCell className="text-right text-xs tabular-nums">{formatBytes(s.size)}</TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </Card>
      <Sheet open={open !== null} onOpenChange={(o) => !o && setOpenId(null)}>
        <SheetContent className="w-full overflow-y-auto sm:max-w-xl">
          {open && (
            <SubmissionView
              key={open.id}
              initial={open}
              onChanged={() => {
                changed()
                void list.refresh()
              }}
            />
          )}
        </SheetContent>
      </Sheet>
    </div>
  )
}

/** One submission: its file, the decisions, the threads, and what the viewer may do. */
function SubmissionView({ initial, onChanged }: { initial: Submission; onChanged: () => void }) {
  const { me } = useAuth()
  const [s, setS] = useState(initial)
  const [note, setNote] = useState("")
  const [newThread, setNewThread] = useState("")
  const [replies, setReplies] = useState<Record<string, string>>({})
  const [reviewers, setReviewers] = useState(initial.reviewers.map((r) => r.email).join(", "))
  const [busy, setBusy] = useState<string | null>(null)
  const [confirm, setConfirm] = useState<"withdraw" | "rollback" | null>(null)
  useEffect(() => setS(initial), [initial])

  const login = me?.login ?? ""
  const admin = !!me?.is_admin
  const uploader = s.uploaded_by === login
  const reviewer = s.reviewers.some((r) => r.login === login)
  const decided = s.decisions.some((d) => d.by === login)
  const pending = s.status === "pending"
  const holdsContent = pending || s.status === "declined" || s.status === "withdrawn"
  const image = s.content_type.startsWith("image/") && s.content_type !== "image/svg+xml"

  const act = async (what: string, run: () => Promise<Submission>, done?: string) => {
    setBusy(what)
    try {
      const next = await run()
      setS(next)
      onChanged()
      if (done) toast.success(done)
      return true
    } catch (e) {
      toast.error(errorMessage(e))
      return false
    } finally {
      setBusy(null)
    }
  }

  const decide = (approve: boolean) =>
    void act(approve ? "approve" : "decline", () => api.decideSubmission(s.id, approve, note.trim() || undefined)).then((ok) => {
      if (!ok) return
      setNote("")
      toast.success(approve ? "Approved." : "Declined; the uploader is told.")
    })

  return (
    <>
      <SheetHeader>
        <SheetTitle className="break-all">{s.name}</SheetTitle>
        <SheetDescription className="break-all">
          {s.tessellation} · {s.path} · {s.base_version === null ? "a new file" : `a new version (replaces version ${s.base_version})`}
        </SheetDescription>
      </SheetHeader>
      <div className="grid gap-5 px-4 pb-6 text-sm">
        <div className="flex flex-wrap items-center gap-2">
          <StatusBadge status={s.status} />
          <span className="text-muted-foreground tabular-nums">
            {s.approvals} of {s.required} approvals · {s.open_threads} open thread(s)
          </span>
        </div>
        {pending && s.waiting_on && <p className="rounded-md border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-xs">{s.waiting_on}</p>}
        <div className="text-muted-foreground grid gap-0.5 text-xs">
          <span>
            Uploaded by {s.uploaded_by} at {formatTimestamp(s.uploaded_at)}
          </span>
          <span>
            {formatBytes(s.size)} · {s.content_type}
            {s.scan ? ` · scan: ${s.scan.status}` : ""}
          </span>
          {s.status === "approved" && <span>Live as version {s.live_version} since {formatTimestamp(s.decided_at)}</span>}
          {s.status === "rolled_back" && (
            <span>
              Rolled back by {s.rolled_back_by} at {formatTimestamp(s.rolled_back_at)}
            </span>
          )}
          {s.status === "withdrawn" && <span>Withdrawn by {s.withdrawn_by}</span>}
        </div>
        {holdsContent && (
          <div className="grid gap-2">
            {image && <img src={submissionContentUrl(s.id)} alt={s.name} className="bg-muted max-h-72 rounded-md border object-contain" />}
            <Button variant="outline" size="sm" className="w-fit" asChild>
              <a href={submissionContentUrl(s.id, true)}>
                <IconDownload className="size-4" /> Download to review
              </a>
            </Button>
          </div>
        )}

        <section className="grid gap-2">
          <h3 className="font-medium">Reviewers</h3>
          <ul className="grid gap-1">
            {s.reviewers.map((r) => {
              const d = s.decisions.find((x) => x.by === r.login)
              return (
                <li key={r.login} className="flex flex-wrap items-center gap-2 text-xs">
                  <span className="font-medium">{r.login}</span>
                  <span className="text-muted-foreground">{r.email}</span>
                  {r.login === s.uploaded_by && <Badge variant="outline">uploader: can't approve</Badge>}
                  {d && <Badge variant={d.decision === "approve" ? "default" : "destructive"}>{d.decision === "approve" ? "approved" : "declined"}</Badge>}
                  {d?.note && <span className="text-muted-foreground w-full pl-2">"{d.note}"</span>}
                </li>
              )
            })}
          </ul>
          {admin && pending && (
            <div className="flex gap-2">
              <Input className="h-8" value={reviewers} onChange={(e) => setReviewers(e.target.value)} aria-label="Reviewers' email addresses" placeholder="Reviewers' email addresses" />
              <Button
                variant="outline"
                size="sm"
                disabled={busy !== null}
                onClick={() =>
                  void act(
                    "reviewers",
                    () => api.setSubmissionReviewers(s.id, reviewers.split(/[\s,;]+/).filter(Boolean)),
                    "Reviewers changed.",
                  )
                }
              >
                Change
              </Button>
            </div>
          )}
        </section>

        {pending && reviewer && !uploader && !decided && (
          <section className="grid gap-2">
            <h3 className="font-medium">Your decision</h3>
            <Textarea value={note} onChange={(e) => setNote(e.target.value)} placeholder="A note for the uploader (optional)" rows={2} maxLength={10000} />
            <div className="flex gap-2">
              <Button size="sm" disabled={busy !== null} onClick={() => decide(true)}>
                {busy === "approve" ? <IconLoader2 className="size-4 animate-spin" /> : <IconCheck className="size-4" />} Approve
              </Button>
              <Button size="sm" variant="destructive" disabled={busy !== null} onClick={() => decide(false)}>
                {busy === "decline" ? <IconLoader2 className="size-4 animate-spin" /> : <IconX className="size-4" />} Decline
              </Button>
            </div>
            <p className="text-muted-foreground text-xs">One decline declines the upload. To go live it needs {s.required} approval(s) and no open thread.</p>
          </section>
        )}

        <section className="grid gap-3">
          <h3 className="font-medium">Threads</h3>
          {s.threads.length === 0 && <p className="text-muted-foreground text-xs">No threads.</p>}
          {s.threads.map((t) => (
            <div key={t.id} className={cn("grid gap-2 rounded-md border p-3", t.resolved && "opacity-70")}>
              <div className="flex items-start justify-between gap-2">
                <div className="text-xs">
                  <span className="font-medium">{t.by}</span> <span className="text-muted-foreground">{formatTimestamp(t.at)}</span>
                </div>
                <Button variant="ghost" size="sm" className="h-7 text-xs" disabled={busy !== null} onClick={() => void act(`thread-${t.id}`, () => api.resolveThread(s.id, t.id, !t.resolved))}>
                  {t.resolved ? "Reopen" : "Resolve"}
                </Button>
              </div>
              <p className="whitespace-pre-wrap">{t.body}</p>
              {t.replies.map((r, i) => (
                <div key={i} className="border-l-2 pl-3">
                  <div className="text-xs">
                    <span className="font-medium">{r.by}</span> <span className="text-muted-foreground">{formatTimestamp(r.at)}</span>
                  </div>
                  <p className="whitespace-pre-wrap">{r.body}</p>
                </div>
              ))}
              {t.resolved ? (
                <p className="text-muted-foreground text-xs">Resolved by {t.resolved_by}</p>
              ) : (
                <div className="flex gap-2">
                  <Input className="h-8" value={replies[t.id] ?? ""} onChange={(e) => setReplies({ ...replies, [t.id]: e.target.value })} placeholder="Reply" aria-label="Reply" />
                  <Button
                    size="sm"
                    variant="outline"
                    disabled={busy !== null || !(replies[t.id] ?? "").trim()}
                    onClick={() => void act(`reply-${t.id}`, () => api.commentOnSubmission(s.id, replies[t.id], t.id)).then((ok) => ok && setReplies({ ...replies, [t.id]: "" }))}
                  >
                    Reply
                  </Button>
                </div>
              )}
            </div>
          ))}
          <Textarea value={newThread} onChange={(e) => setNewThread(e.target.value)} placeholder="Start a thread: a question or a change to make" rows={2} maxLength={10000} />
          <Button
            size="sm"
            variant="outline"
            className="w-fit"
            disabled={busy !== null || !newThread.trim()}
            onClick={() => void act("thread", () => api.commentOnSubmission(s.id, newThread)).then((ok) => ok && setNewThread(""))}
          >
            <IconMessage className="size-4" /> Start thread
          </Button>
          {pending && <p className="text-muted-foreground text-xs">Every thread must be resolved before the upload goes live.</p>}
        </section>

        <div className="flex flex-wrap gap-2 border-t pt-4">
          {pending && (uploader || admin) && (
            <Button variant="outline" size="sm" onClick={() => setConfirm("withdraw")}>
              Withdraw
            </Button>
          )}
          {s.status === "approved" && (admin || reviewer) && (
            <Button variant="outline" size="sm" onClick={() => setConfirm("rollback")}>
              <IconArrowBackUp className="size-4" /> Roll back
            </Button>
          )}
        </div>
      </div>
      <ConfirmDialog
        open={confirm !== null}
        onOpenChange={(o) => !o && setConfirm(null)}
        title={confirm === "rollback" ? `Roll back ${s.name}?` : `Withdraw ${s.name}?`}
        description={
          confirm === "rollback"
            ? s.base_version === null
              ? "The file this upload created goes to the trash, at once. The uploader is told."
              : `Version ${s.base_version} is restored as a new version, live at once. The uploader is told.`
            : "The upload won't go live. Its content is kept until the trash's retention ends, then removed."
        }
        confirmLabel={confirm === "rollback" ? "Roll back" : "Withdraw"}
        onConfirm={async () => {
          const next = confirm === "rollback" ? await api.rollbackSubmission(s.id) : await api.withdrawSubmission(s.id)
          setS(next)
          onChanged()
          toast.success(confirm === "rollback" ? "Rolled back." : "Withdrawn.")
        }}
      />
    </>
  )
}
