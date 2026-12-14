import { createContext, useContext, useEffect } from "react"
import { usePoll } from "@/hooks/use-poll"
import { api, REVIEWS_CHANGED_EVENT, type Submission } from "@/lib/api"
import { useAuth } from "@/lib/auth"

export interface ReviewQueue {
  /** Pending uploads this user can see (administrators: all of them). */
  pending: Submission[]
  /** Pending uploads waiting for this user's decision. */
  mine: Submission[]
  /** What the badges show: administrators count every pending upload. */
  count: number
}

/** True when `s` waits for `login`'s decision. */
export function waitsFor(s: Submission, login: string): boolean {
  return (
    s.status === "pending" &&
    s.uploaded_by !== login &&
    s.reviewers.some((r) => r.login === login) &&
    !s.decisions.some((d) => d.by === login)
  )
}

export const ReviewQueueContext = createContext<ReviewQueue | undefined>(undefined)

/** Both the header and the sidebar read the same snapshot. */
export function useReviewQueue(): ReviewQueue | undefined {
  return useContext(ReviewQueueContext)
}

/** Pending uploads, refreshed every minute and after any review action. */
export function usePendingReviews(): ReviewQueue | undefined {
  const { me } = useAuth()
  const state = usePoll(() => (me ? api.approvals({ status: "pending" }) : Promise.resolve([])), 60_000, [me?.login])
  const refresh = state.refresh
  useEffect(() => {
    const again = () => void refresh()
    window.addEventListener(REVIEWS_CHANGED_EVENT, again)
    return () => window.removeEventListener(REVIEWS_CHANGED_EVENT, again)
  }, [refresh])
  if (!state.data || !me) return undefined
  const mine = state.data.filter((s) => waitsFor(s, me.login))
  return { pending: state.data, mine, count: me.is_admin ? state.data.length : mine.length }
}
