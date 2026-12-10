import { IconBell } from "@tabler/icons-react"

import { Button } from "@/components/ui/button"
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import { useReviewQueue, waitsFor } from "@/hooks/use-review-queue"
import { useAuth } from "@/lib/auth"
import { formatBytes, formatTimestamp } from "@/lib/format"
import { navigate } from "@/lib/router"

const SHOWN = 8

/** The header's bell: uploads waiting for review, with a count. */
export function ReviewBell() {
  const { me } = useAuth()
  const queue = useReviewQueue()
  if (!me) return null
  const count = queue?.count ?? 0
  const items = queue?.pending ?? []
  const label = count === 0 ? "No uploads waiting for review" : `${count} upload${count === 1 ? "" : "s"} waiting for review`

  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button variant="ghost" size="icon" className="relative size-8" aria-label={label} title={label}>
          <IconBell className="size-5" />
          {count > 0 && (
            <span className="bg-destructive absolute -top-0.5 -right-0.5 flex h-4 min-w-4 items-center justify-center rounded-full px-1 text-[10px] font-semibold text-white tabular-nums">
              {count > 99 ? "99+" : count}
            </span>
          )}
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-80">
        <DropdownMenuLabel>Uploads waiting for review</DropdownMenuLabel>
        <DropdownMenuSeparator />
        {items.length === 0 ? (
          <div className="text-muted-foreground px-2 py-3 text-sm">
            Nothing is waiting. With file approvals on for a files tessellation, its uploads show up here until they're approved.
          </div>
        ) : (
          items.slice(0, SHOWN).map((s) => (
            <DropdownMenuItem key={s.id} className="flex flex-col items-start gap-0.5" onSelect={() => navigate(`/reviews?id=${encodeURIComponent(s.id)}`)}>
              <span className="w-full truncate font-medium">
                {s.name}
                {waitsFor(s, me.login) && <span className="text-destructive ml-2 text-xs font-normal">needs your review</span>}
              </span>
              <span className="text-muted-foreground text-xs">
                {s.tessellation} · {s.uploaded_by} · {formatBytes(s.size)} · {formatTimestamp(s.uploaded_at)}
              </span>
            </DropdownMenuItem>
          ))
        )}
        <DropdownMenuSeparator />
        <DropdownMenuItem onSelect={() => navigate("/reviews")} className="justify-center font-medium">
          Open the review queue{items.length > SHOWN ? ` (${items.length})` : ""}
        </DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  )
}
