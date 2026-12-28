import { useEffect, useRef, useState } from "react"
import { IconLogin2 } from "@tabler/icons-react"

import { Button } from "@/components/ui/button"
import { api, errorMessage } from "@/lib/api"
import { toast } from "@/lib/toast"

/** The callback page announces itself with this type, on a channel of the same name. */
const CALLBACK = "hexdb-mcp-oauth"
/** The server forgets a sign-in after ten minutes. */
const EXPIRES_MS = 10 * 60_000

type Returned = { code: string; state: string; iss?: string }

/**
 * Wait for the callback page to pass back the one-use code for this sign-in. The browser cuts the
 * link between this page and a window that visited another site (Cross-Origin-Opener-Policy), so the
 * channel is what arrives; the window can't be asked whether it was closed either.
 */
function returned(state: string, popup: Window, signal: AbortSignal): Promise<Returned> {
  return new Promise((resolve, reject) => {
    const channel = new BroadcastChannel(CALLBACK)
    const stop = () => {
      clearTimeout(timer)
      channel.close()
      window.removeEventListener("message", onMessage)
      signal.removeEventListener("abort", onAbort)
    }
    const take = (data: unknown) => {
      const d = data as { type?: unknown; code?: unknown; state?: unknown; iss?: unknown } | null
      // Another tab's sign-in, or something else entirely.
      if (d?.type !== CALLBACK || d.state !== state) return
      stop()
      if (typeof d.code === "string") resolve({ code: d.code, state, ...(typeof d.iss === "string" ? { iss: d.iss } : {}) })
      else reject(new Error("The provider didn't sign you in. Start again."))
    }
    const onMessage = (e: MessageEvent) => {
      if (e.origin === window.location.origin && e.source === popup) take(e.data)
    }
    const onAbort = () => {
      stop()
      reject(new DOMException("Canceled", "AbortError"))
    }
    const timer = setTimeout(() => {
      stop()
      reject(new Error("The sign-in ran out of time. Start again."))
    }, EXPIRES_MS)
    channel.onmessage = (e) => take(e.data)
    window.addEventListener("message", onMessage)
    signal.addEventListener("abort", onAbort)
  })
}

async function signIn(id: string, popup: Window, signal: AbortSignal) {
  const { authorization_url } = await api.startMcpSignIn(id)
  const url = new URL(authorization_url)
  const state = url.searchParams.get("state")
  if (url.protocol !== "https:" || !state) throw new Error("The provider's sign-in address can't be used.")
  const back = url.searchParams.get("redirect_uri")
  if (back && new URL(back).origin !== window.location.origin) {
    throw new Error(`Sign-in returns to ${new URL(back).origin}. Open the admin UI there and sign in again.`)
  }
  signal.throwIfAborted()
  const answer = returned(state, popup, signal)
  popup.location.href = url.href
  await api.finishMcpSignIn(id, await answer)
}

/** Sign in at a provider as yourself, in a window of its own. */
export function McpSignIn({ id, label, onDone, size = "sm" }: { id: string; label: string; onDone: () => void; size?: "sm" | "default" }) {
  const [waiting, setWaiting] = useState<AbortController | null>(null)
  const [error, setError] = useState<string | null>(null)
  const current = useRef<AbortController | null>(null)
  useEffect(() => () => current.current?.abort(), [])

  const start = async () => {
    setError(null)
    // Opened during the click: browsers block a window opened after waiting for the server.
    const popup = window.open("", "_blank", "popup,width=560,height=720")
    if (!popup) return setError("Your browser blocked the sign-in window. Allow pop-ups for this site and try again.")
    const run = new AbortController()
    current.current = run
    setWaiting(run)
    try {
      await signIn(id, popup, run.signal)
      toast.success(`Signed in to ${label}.`)
      onDone()
    } catch (e) {
      popup.close()
      if (!run.signal.aborted) setError(errorMessage(e))
    } finally {
      setWaiting(null)
    }
  }

  return (
    <span className="inline-flex flex-wrap items-center gap-2 text-xs">
      {waiting ? (
        <>
          <span className="text-muted-foreground" role="status">
            Finish signing in in the other window.
          </span>
          <Button type="button" size={size} variant="ghost" onClick={() => waiting.abort()}>
            Cancel
          </Button>
        </>
      ) : (
        <Button type="button" size={size} variant="ghost" aria-label={`Sign in to ${label}`} onClick={() => void start()}>
          <IconLogin2 /> Sign in
        </Button>
      )}
      {error && (
        <span className="text-destructive" role="alert">
          {error}
        </span>
      )}
    </span>
  )
}
