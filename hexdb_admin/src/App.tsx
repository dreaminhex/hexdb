import { lazy, Suspense } from "react"

import { AppSidebar } from "@/components/app-sidebar"
import { AreaTabs } from "@/components/area-tabs"
import { SiteHeader } from "@/components/site-header"
import { NoticeBar } from "@/components/notice-bar"
import { SidebarInset, SidebarProvider } from "@/components/ui/sidebar"
import { Toaster } from "@/components/ui/sonner"
import { AuthProvider, has, useAuth, type Requirement } from "@/lib/auth"
import { locate } from "@/lib/areas"
import { ReviewQueueContext, usePendingReviews } from "@/hooks/use-review-queue"
import { useRoute } from "@/lib/router"
import { ShareView } from "@/pages/share-view"
import { LoginPage } from "@/pages/login"

// Each page loads on first visit.
const AccountPage = lazy(() => import("@/pages/account").then((m) => ({ default: m.AccountPage })))
const AskPage = lazy(() => import("@/pages/ask").then((m) => ({ default: m.AskPage })))
const SharesPage = lazy(() => import("@/pages/shares").then((m) => ({ default: m.SharesPage })))
const DeletesPage = lazy(() => import("@/pages/deletes").then((m) => ({ default: m.DeletesPage })))
const BlocklistPage = lazy(() => import("@/pages/blocklist").then((m) => ({ default: m.BlocklistPage })))
const AccessPage = lazy(() => import("@/pages/access").then((m) => ({ default: m.AccessPage })))
const SecurityReviewsPage = lazy(() => import("@/pages/security-reviews").then((m) => ({ default: m.SecurityReviewsPage })))
const QuarantinePage = lazy(() => import("@/pages/quarantine").then((m) => ({ default: m.QuarantinePage })))
const AuditPage = lazy(() => import("@/pages/audit").then((m) => ({ default: m.AuditPage })))
const LogsPage = lazy(() => import("@/pages/logs").then((m) => ({ default: m.LogsPage })))
const OverviewPage = lazy(() => import("@/pages/overview").then((m) => ({ default: m.OverviewPage })))
const PluginsPage = lazy(() => import("@/pages/plugins").then((m) => ({ default: m.PluginsPage })))
const RolesPage = lazy(() => import("@/pages/roles").then((m) => ({ default: m.RolesPage })))
const SettingsPage = lazy(() => import("@/pages/settings").then((m) => ({ default: m.SettingsPage })))
const TessellationsPage = lazy(() => import("@/pages/tessellations").then((m) => ({ default: m.TessellationsPage })))
const UpdatesPage = lazy(() => import("@/pages/updates").then((m) => ({ default: m.UpdatesPage })))
const IntegrationsPage = lazy(() => import("@/pages/integrations").then((m) => ({ default: m.IntegrationsPage })))
const PartitionsPage = lazy(() => import("@/pages/partitions").then((m) => ({ default: m.PartitionsPage })))
const UsersPage = lazy(() => import("@/pages/users").then((m) => ({ default: m.UsersPage })))
const QueriesPage = lazy(() => import("@/pages/queries").then((m) => ({ default: m.QueriesPage })))
const QueryPerformancePage = lazy(() => import("@/pages/query-performance").then((m) => ({ default: m.QueryPerformancePage })))
const DocumentsPage = lazy(() => import("@/pages/documents").then((m) => ({ default: m.DocumentsPage })))
const QueuesPage = lazy(() => import("@/pages/queues").then((m) => ({ default: m.QueuesPage })))
const SchemasPage = lazy(() => import("@/pages/schemas").then((m) => ({ default: m.SchemasPage })))
const StreamsPage = lazy(() => import("@/pages/streams").then((m) => ({ default: m.StreamsPage })))
const FunctionsPage = lazy(() => import("@/pages/functions").then((m) => ({ default: m.FunctionsPage })))
const ReviewsPage = lazy(() => import("@/pages/reviews").then((m) => ({ default: m.ReviewsPage })))
const FilesPage = lazy(() => import("@/pages/files").then((m) => ({ default: m.FilesPage })))

const PAGES: Record<string, React.ComponentType> = {
  "/": OverviewPage,
  "/queries": QueriesPage,
  "/queries/performance": QueryPerformancePage,
  "/ask": AskPage,
  "/tessellations": TessellationsPage,
  "/schemas": SchemasPage,
  "/documents": DocumentsPage,
  "/files": FilesPage,
  "/reviews": ReviewsPage,
  "/deletes": DeletesPage,
  "/shares": SharesPage,
  "/streams": StreamsPage,
  "/queues": QueuesPage,
  "/functions": FunctionsPage,
  "/users": UsersPage,
  "/roles": RolesPage,
  "/audit": AuditPage,
  "/quarantine": QuarantinePage,
  "/blocklist": BlocklistPage,
  "/security-reviews": SecurityReviewsPage,
  "/access": AccessPage,
  "/logs": LogsPage,
  "/plugins": PluginsPage,
  "/updates": UpdatesPage,
  "/integrations": IntegrationsPage,
  "/partitions": PartitionsPage,
  "/settings": SettingsPage,
  "/account": AccountPage,
}

// One poll and one change listener per signed-in shell. Keep page renders
// independent of poll updates by passing the shell through as children.
function ReviewQueueProvider({ children }: { children: React.ReactNode }) {
  const queue = usePendingReviews()
  return <ReviewQueueContext.Provider value={queue}>{children}</ReviewQueueContext.Provider>
}

function Shell() {
  const { me } = useAuth()
  const route = useRoute()

  if (me === undefined) {
    return <div className="text-muted-foreground flex min-h-svh items-center justify-center text-sm">Loading…</div>
  }
  if (me === null) {
    return <LoginPage />
  }

  const home = has(me, "status") ? "/" : "/tessellations"
  // Names and permissions are in lib/areas.ts (the server enforces the permissions too).
  const allowed = (path: string) => {
    const page = locate(path)?.page
    return path === "/account" || (!!page && !!PAGES[page.route] && (!page.requires || has(me, page.requires as Requirement)))
  }
  // The Configuration page became part of Settings.
  const wanted = route === "/configuration" ? "/settings" : route
  const active = allowed(wanted) ? wanted : home
  const here = locate(active)
  const Page = PAGES[here?.page.route ?? "/account"]
  const title = here?.page.title ?? "Your account"

  return (
    <ReviewQueueProvider key={me.login}>
      <SidebarProvider className={active === "/ask" ? "h-dvh min-h-0 overflow-hidden" : undefined}>
        <AppSidebar variant="inset" activeRoute={active} />
        <SidebarInset className={active === "/ask" ? "min-h-0 min-w-0 overflow-hidden" : "min-w-0"}>
          <title>{`${title} · HexDB`}</title>
          <NoticeBar />
          <SiteHeader title={here?.area.title ?? "Your account"} />
          <AreaTabs route={active} />
          <div className="flex min-h-0 flex-1 flex-col">
            <Suspense fallback={<div className="text-muted-foreground p-6 text-sm">Loading…</div>}>
              <Page />
            </Suspense>
          </div>
        </SidebarInset>
      </SidebarProvider>
    </ReviewQueueProvider>
  )
}

function App() {
  const route = useRoute()
  // A sharing link's page is for people without an account: no sign-in, no app chrome.
  if (route.startsWith("/s/")) {
    return <ShareView code={route.slice(3).split("/")[0]} />
  }
  return (
    <AuthProvider>
      <Shell />
      <Toaster richColors closeButton position="top-center" />
    </AuthProvider>
  )
}

export default App
