import { IconHelp } from "@tabler/icons-react"

import { Button } from "@/components/ui/button"
import { Separator } from "@/components/ui/separator"
import { SidebarTrigger } from "@/components/ui/sidebar"
import { FindAnything } from "@/components/find-anything"
import { ReviewBell } from "@/components/review-bell"
import { ThemeToggle } from "@/components/theme-toggle"

const MANUAL = "https://github.com/dreaminhex/hexdb/blob/main/MANUAL.md"

export function SiteHeader({ title = "Home", actions }: { title?: string; actions?: React.ReactNode }) {
  return (
    <header className="flex h-14 shrink-0 items-center gap-2 border-b">
      <div className="flex w-full items-center gap-1 px-4 lg:gap-2 lg:px-6">
        <SidebarTrigger className="-ml-1" />
        <Separator orientation="vertical" className="mx-2 data-[orientation=vertical]:h-4" />
        <h1 className="truncate text-base font-semibold">{title}</h1>
        <div className="ml-auto flex items-center gap-2">
          {actions}
          <FindAnything />
          <Button variant="ghost" asChild size="icon" className="hidden size-8 sm:flex" title="Help: the manual">
            <a href={MANUAL} rel="noopener noreferrer" target="_blank" aria-label="Help: open the manual">
              <IconHelp />
            </a>
          </Button>
          <ReviewBell />
          <ThemeToggle />
        </div>
      </div>
    </header>
  )
}
