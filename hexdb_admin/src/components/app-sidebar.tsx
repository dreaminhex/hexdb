import * as React from "react"
import {
  IconBolt,
  IconDatabase,
  IconFolders,
  IconHome,
  IconLogout,
  IconPlugConnected,
  IconServer,
  IconSettings,
  IconShieldLock,
  IconTerminal2,
  IconUserCircle,
  IconUsers,
} from "@tabler/icons-react"

import TessMenuSvg from "@/components/tess-menu.svg?react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Sidebar,
  SidebarContent,
  SidebarFooter,
  SidebarGroup,
  SidebarGroupContent,
  SidebarHeader,
  SidebarMenu,
  SidebarMenuButton,
  SidebarMenuItem,
  SidebarSeparator,
} from "@/components/ui/sidebar"
import { usePoll } from "@/hooks/use-poll"
import { useReviewQueue } from "@/hooks/use-review-queue"
import { AREAS, locate, type Area } from "@/lib/areas"
import { has, useAuth, type Requirement } from "@/lib/auth"
import { href, linkHandler } from "@/lib/router"
import { cn } from "@/lib/utils"

function TessMenuIcon() {
  return <TessMenuSvg aria-hidden="true" focusable="false" />
}

const ICONS: Record<string, React.ComponentType> = {
  home: IconHome,
  ask: TessMenuIcon,
  query: IconTerminal2,
  data: IconDatabase,
  files: IconFolders,
  automation: IconBolt,
  people: IconUsers,
  security: IconShieldLock,
  connections: IconPlugConnected,
  servers: IconServer,
  settings: IconSettings,
}

/** The signed-in user, with links to the account page and to sign out. */
function SignedInUser({ active }: { active: boolean }) {
  const { me, signOut } = useAuth()
  if (!me) return null
  return (
    <div className="flex items-center gap-1">
      <a
        href={href("/account")}
        onClick={linkHandler("/account")}
        className={cn("hover:bg-sidebar-accent flex min-w-0 flex-1 items-center gap-2 rounded-md p-2", active && "bg-sidebar-accent")}
        title="Account: password and API keys"
      >
        <IconUserCircle className="text-muted-foreground size-4 shrink-0" />
        <span className="grid min-w-0 text-left text-sm leading-tight">
          <span className="truncate font-medium">{me.login}</span>
          <span className="text-muted-foreground truncate text-xs">{me.is_admin ? "Administrator" : me.roles.map((r) => r.name).join(", ") || "No roles"}</span>
        </span>
      </a>
      <Button variant="ghost" size="icon" className="text-muted-foreground size-8 shrink-0" aria-label="Sign out" title="Sign out" onClick={() => void signOut()}>
        <IconLogout />
      </Button>
    </div>
  )
}

/** An area of the menu: opens its first page the user may see. */
function AreaLink({ area, route, active, count }: { area: Area; route: string; active: boolean; count?: number }) {
  const Icon = ICONS[area.id]
  return (
    <SidebarMenuButton tooltip={area.title} isActive={active} asChild>
      <a href={href(route)} onClick={linkHandler(route)} aria-current={active ? "page" : undefined}>
        <Icon />
        <span>{area.title}</span>
        {!!count && (
          <Badge className="ml-auto h-5 min-w-5 justify-center rounded-full px-1.5 text-[10px] tabular-nums" aria-label={`${count} waiting for approval`}>
            {count}
          </Badge>
        )}
      </a>
    </SidebarMenuButton>
  )
}

/** This hex's name, role and health, refreshed every 30 seconds. */
function HexIdentity() {
  const health = usePoll(
    () => fetch("/health").then((r) => (r.ok ? r.json() : Promise.reject(new Error(r.statusText)))),
    30_000,
  )
  const data = health.data as { name: string; hex_type: string; version: string } | undefined
  const online = !!data && !health.error

  return (
    <div className="flex items-center gap-3 rounded-md px-2 py-1.5">
      <span className="relative flex size-2.5 shrink-0">
        {online && <span className="bg-status-good absolute inline-flex size-full animate-ping rounded-full opacity-40" />}
        <span className={cn("relative inline-flex size-2.5 rounded-full", online ? "bg-status-good" : "bg-destructive")} />
      </span>
      <div className="grid min-w-0 flex-1 text-left text-sm leading-tight">
        <span className="truncate font-medium">{data?.name ?? (health.loading ? "Connecting…" : "Unreachable")}</span>
        <span className="text-muted-foreground truncate text-xs">
          {data ? `${data.hex_type} · v${data.version}` : "HexDB"}
        </span>
      </div>
    </div>
  )
}

export function AppSidebar({ activeRoute = "/", ...props }: React.ComponentProps<typeof Sidebar> & { activeRoute?: string }) {
  const { me } = useAuth()
  const areas = AREAS.map((area) => ({ area, first: area.pages.find((p) => !p.requires || has(me, p.requires as Requirement)) })).flatMap(({ area, first }) =>
    first ? [{ area, route: first.route }] : [],
  )
  const here = locate(activeRoute)?.area.id
  // Uploads waiting for review (administrators: all pending): the count on "Files".
  const queue = useReviewQueue()
  return (
    <Sidebar collapsible="offcanvas" {...props}>
      <SidebarHeader>
        <SidebarMenu>
          <SidebarMenuItem>
            <a href={href("/")} onClick={linkHandler("/")} aria-label="HexDB dashboard">
              {/* Transparent, with outlined lettering, so one image works in light and dark themes. */}
              <img src={href("/hexdb_lg.png")} alt="HexDB" className="h-9 w-auto invert hue-rotate-180 dark:invert-0 dark:hue-rotate-0" />
            </a>
          </SidebarMenuItem>
          <SidebarMenuItem>
            <HexIdentity />
          </SidebarMenuItem>
        </SidebarMenu>
      </SidebarHeader>
      <SidebarContent>
        <SidebarGroup>
          <SidebarGroupContent>
            <SidebarMenu>
              {areas.map(({ area, route }) => (
                <SidebarMenuItem key={area.id}>
                  <AreaLink area={area} route={route} active={area.id === here} count={area.id === "files" ? queue?.count : undefined} />
                </SidebarMenuItem>
              ))}
            </SidebarMenu>
          </SidebarGroupContent>
        </SidebarGroup>
      </SidebarContent>
      <SidebarSeparator />
      <SidebarFooter>
        <SignedInUser active={activeRoute === "/account"} />
      </SidebarFooter>
    </Sidebar>
  )
}
