import { IconChevronRight } from "@tabler/icons-react"

import { cn } from "@/lib/utils"

/** A page's longer explanation, closed until someone wants it: the line under the heading says what the page is for. */
export function HowItWorks({ children, className }: { children: React.ReactNode; className?: string }) {
  return (
    <details className={cn("group min-w-0 text-sm", className)}>
      <summary className="text-muted-foreground hover:text-foreground inline-flex cursor-pointer list-none items-center gap-1 rounded-sm [&::-webkit-details-marker]:hidden">
        <IconChevronRight className="size-4 transition-transform group-open:rotate-90" /> How this works
      </summary>
      <div className="text-muted-foreground mt-2 max-w-4xl space-y-1.5 pl-5">{children}</div>
    </details>
  )
}
