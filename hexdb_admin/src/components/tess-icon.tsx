import { cn } from "@/lib/utils"

/**
 * Tess, HexDB's AI agent. `full` is the detailed drawing, for 48 px and up; the compact one stays
 * clear down to 16 px. Decorative: whatever shows it also says Tess in text.
 */
export function TessIcon({ className, full = false, thinking = false }: { className?: string; full?: boolean; thinking?: boolean }) {
  return (
    <img
      src={`${import.meta.env.BASE_URL}${full ? "tess.svg" : "tess-compact.svg"}`}
      alt=""
      draggable={false}
      className={cn("size-4 shrink-0", thinking && "motion-safe:animate-pulse", className)}
    />
  )
}
