import { cn } from "@/lib/utils"

/**
 * Tess, HexDB's AI agent: a hexagon with a face. Everything that shows Tess uses this, so new
 * artwork goes here. It takes its color from the text around it, down to 16 px.
 */
export function TessIcon({ className, thinking = false }: { className?: string; thinking?: boolean }) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={2}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      className={cn("size-4 shrink-0", thinking && "motion-safe:animate-pulse", className)}
    >
      <path d="M12 2.5 20.2 7.2v9.6L12 21.5l-8.2-4.7V7.2Z" />
      {/* Looking up while thinking, at you otherwise. */}
      <path d={thinking ? "M9 9v.01M15 9v.01" : "M9 10.5v.01M15 10.5v.01"} strokeWidth={2.6} />
      <path d={thinking ? "M10.5 15h3" : "M9 14.2c1.6 1.8 4.4 1.8 6 0"} />
    </svg>
  )
}
