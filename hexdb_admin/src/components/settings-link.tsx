import { href, linkHandler } from "@/lib/router"

/** A link straight to a settings topic, or to one setting in it. */
export function SettingsLink({ topic, setting, children }: { topic: string; setting?: string; children: React.ReactNode }) {
  const to = `/settings/${topic}${setting ? `?find=${encodeURIComponent(setting)}` : ""}`
  return (
    <a href={href(to)} onClick={linkHandler(to)} className="text-foreground underline underline-offset-2">
      {children}
    </a>
  )
}
