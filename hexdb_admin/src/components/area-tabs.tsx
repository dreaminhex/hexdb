import { useReviewQueue } from "@/hooks/use-review-queue"
import { locate, type AreaPage } from "@/lib/areas"
import { has, useAuth, type Requirement } from "@/lib/auth"
import { href, linkHandler } from "@/lib/router"
import { cn } from "@/lib/utils"

/** The current area's pages as tabs, with a line saying what the open one is for. */
export function AreaTabs({ route }: { route: string }) {
  const { me } = useAuth()
  const queue = useReviewQueue()
  const here = locate(route)
  if (!here || here.area.id === "settings" || here.area.id === "ask") return null
  const pages = here.area.pages.filter((p: AreaPage) => !p.requires || has(me, p.requires as Requirement))
  return (
    <div className="border-b px-4 lg:px-6">
      {pages.length > 1 && (
        <nav aria-label={`${here.area.title} pages`} className="-mb-px -ml-3 flex gap-1 overflow-x-auto">
          {pages.map((p) => {
            const active = p.route === here.page.route
            const count = p.route === "/reviews" ? queue?.count : undefined
            return (
              <a
                key={p.route}
                href={href(p.route)}
                onClick={linkHandler(p.route)}
                aria-current={active ? "page" : undefined}
                className={cn(
                  "flex items-center gap-1.5 border-b-2 px-3 py-2.5 text-sm font-medium whitespace-nowrap",
                  active ? "border-primary text-foreground" : "text-muted-foreground hover:text-foreground border-transparent",
                )}
              >
                {p.title}
                {!!count && <span className="bg-primary text-primary-foreground rounded-full px-1.5 text-[10px] tabular-nums">{count}</span>}
              </a>
            )
          })}
        </nav>
      )}
      {here.page.blurb && <p className={cn("text-muted-foreground py-2.5 text-sm", pages.length > 1 && "-mx-4 border-t px-4 lg:-mx-6 lg:px-6")}>{here.page.blurb}</p>}
    </div>
  )
}
