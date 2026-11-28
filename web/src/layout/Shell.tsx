import { useQuery } from "@tanstack/react-query";
import { Suspense, useCallback, useEffect, useState } from "react";
import { Link, NavLink, Outlet, useLocation } from "react-router-dom";
import { api, setCsrf } from "../api";
import { useAuth } from "../auth";
import { Icon, DyminiPanelMark } from "../components/icons";
import {
  CommandPalette,
  ConnectionStatus,
  PaletteButton,
  usePaletteShortcut,
} from "../components/command-palette";
import { InsecureBanner } from "../components/insecure-banner";
import { LoadBanner, useLoad } from "../components/load";
import { Avatar, Skeleton } from "../components/ui";
import { useT } from "../i18n";
import { setDarkTheme, useDarkTheme } from "../theme";
import type { Schemas } from "../types";
import {
  NAV_GROUPS,
  matchesNavChild,
  matchesNavItem,
  resolveLocation,
  type NavChild,
  type NavItem,
} from "./nav";

const SIDEBAR_KEY = "dymini_panel_sidebar_collapsed";
const EXPANDED_KEY = "dymini_panel_sidebar_expanded";

function readCollapsed(): boolean {
  try {
    return localStorage.getItem(SIDEBAR_KEY) === "1";
  } catch {
    return false;
  }
}

function readExpanded(): Record<string, boolean> {
  try {
    const raw = localStorage.getItem(EXPANDED_KEY);
    return raw ? (JSON.parse(raw) as Record<string, boolean>) : {};
  } catch {
    return {};
  }
}

interface NavBadges {
  firingAlerts: number;
  offlineServers: number;
  loadLevel: "ok" | "busy" | "critical";
  backupWarning: boolean;
}

type BadgeIndicator =
  | { count: number; tone: "danger" | "warning" }
  | { dot: true; tone: "danger" | "warning" };

function useNavBadges(): NavBadges {
  const { user } = useAuth();
  const alerts = useQuery({
    queryKey: ["alerts"],
    queryFn: () => api<Schemas["AlertView"][]>("/api/v1/alerts"),
    refetchInterval: 30_000,
    staleTime: 15_000,
  });
  const servers = useQuery({
    queryKey: ["servers"],
    queryFn: () => api<Schemas["ServerView"][]>("/api/v1/servers"),
    refetchInterval: 30_000,
    staleTime: 10_000,
  });
  const backupHealth = useQuery({
    queryKey: ["panel-backup-health"],
    queryFn: () => api<Schemas["PanelBackupHealth"]>("/api/v1/system/panel-backups/health"),
    enabled: user?.role === "admin",
    refetchInterval: 60_000,
    staleTime: 30_000,
    retry: false,
  });
  const load = useLoad();
  return {
    firingAlerts: (alerts.data ?? []).filter((r) => r.enabled && r.state === "firing").length,
    offlineServers: (servers.data ?? []).filter((s) => s.status === "offline").length,
    loadLevel: load.data?.guard.level ?? "ok",
    backupWarning: Boolean(backupHealth.data?.warning),
  };
}

function badgeForChild(to: string, badges: NavBadges): BadgeIndicator | null {
  if (to === "/observe/alerts" && badges.firingAlerts > 0) {
    return { count: badges.firingAlerts, tone: "danger" };
  }
  if (to === "/infrastructure/servers" && badges.offlineServers > 0) {
    return { count: badges.offlineServers, tone: "danger" };
  }
  if (to === "/observe/load" && badges.loadLevel !== "ok") {
    return { dot: true, tone: badges.loadLevel === "critical" ? "danger" : "warning" };
  }
  if (to === "/system/backups" && badges.backupWarning) {
    return { dot: true, tone: "warning" };
  }
  return null;
}

function badgeForSection(item: NavItem, badges: NavBadges): BadgeIndicator | null {
  if (item.id === "observe") {
    if (badges.firingAlerts > 0) {
      return { count: badges.firingAlerts, tone: "danger" };
    }
    if (badges.loadLevel !== "ok") {
      return { dot: true, tone: badges.loadLevel === "critical" ? "danger" : "warning" };
    }
  }
  if (item.id === "infrastructure" && badges.offlineServers > 0) {
    return { count: badges.offlineServers, tone: "danger" };
  }
  if (item.id === "system" && badges.backupWarning) {
    return { dot: true, tone: "warning" };
  }
  return null;
}

function BadgePill({ badge, compact = false }: { badge: BadgeIndicator; compact?: boolean }) {
  if (compact) {
    return (
      <span
        aria-hidden="true"
        className={`absolute top-1.5 right-1.5 size-2 rounded-full ${
          badge.tone === "danger" ? "bg-danger" : "bg-amber"
        }`}
      />
    );
  }
  if ("count" in badge) {
    return (
      <span className="inline-flex h-5 min-w-5 items-center justify-center rounded-full bg-danger-soft px-1.5 text-[11px] font-semibold text-danger tabular-nums">
        {badge.count}
      </span>
    );
  }
  return (
    <span
      className={`size-2 shrink-0 rounded-full ${
        badge.tone === "danger" ? "bg-danger animate-live" : "bg-amber"
      }`}
    />
  );
}

export function Shell() {
  const t = useT();
  const { pathname } = useLocation();
  const [open, setOpen] = useState(false);
  const [collapsed, setCollapsed] = useState(readCollapsed);
  const [palette, setPalette] = useState(false);
  const badges = useNavBadges();
  const active = resolveLocation(pathname);
  const openPalette = useCallback(() => setPalette(true), []);
  const closePalette = useCallback(() => setPalette(false), []);
  usePaletteShortcut(openPalette);

  const toggleCollapsed = useCallback(() => {
    setCollapsed((prev) => {
      const next = !prev;
      try {
        localStorage.setItem(SIDEBAR_KEY, next ? "1" : "0");
      } catch {
        // Ignore storage restrictions.
      }
      return next;
    });
  }, []);

  useEffect(() => {
    setOpen(false);
  }, [pathname]);

  useEffect(() => {
    if (!active) {
      document.title = "Dymini Panel";
      return;
    }
    const title =
      active.parentLabel && active.parentLabel !== active.label
        ? `${t(active.label)} · ${t(active.parentLabel)} · Dymini Panel`
        : `${t(active.label)} · Dymini Panel`;
    document.title = title;
  }, [active, t]);

  useEffect(() => {
    if (!open) {
      return;
    }
    const onKey = (event: KeyboardEvent) => event.key === "Escape" && setOpen(false);
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open]);

  const incidentCount =
    badges.firingAlerts + badges.offlineServers + (badges.loadLevel === "critical" ? 1 : 0);

  const showSubNav =
    Boolean(active?.section?.children?.length) &&
    !pathname.startsWith("/services/") &&
    !pathname.startsWith("/mcp/consent") &&
    !pathname.startsWith("/git/github");

  return (
    <div
      className={`min-h-screen transition-[grid-template-columns] duration-200 ${
        collapsed
          ? "lg:grid lg:grid-cols-[68px_minmax(0,1fr)]"
          : "lg:grid lg:grid-cols-[252px_minmax(0,1fr)]"
      }`}
    >
      <a
        href="#main"
        className="sr-only z-50 rounded-control bg-surface px-3 py-2 focus:not-sr-only focus:fixed focus:top-3 focus:left-3"
      >
        {t("Skip to content")}
      </a>

      <div className="hidden border-r border-line bg-surface lg:block">
        <aside className="sticky top-0 h-screen">
          <Sidebar
            collapsed={collapsed}
            onToggleCollapse={toggleCollapsed}
            badges={badges}
            pathname={pathname}
          />
        </aside>
      </div>

      {open ? (
        <div className="fixed inset-0 z-40 lg:hidden">
          <button
            type="button"
            aria-label={t("Close menu")}
            className="absolute inset-0 bg-ink/30 backdrop-blur-[1px]"
            onClick={() => setOpen(false)}
          />
          <aside className="absolute inset-y-0 left-0 w-[280px] max-w-[85vw] animate-fade-up border-r border-line bg-surface shadow-overlay">
            <Sidebar onClose={() => setOpen(false)} badges={badges} pathname={pathname} />
          </aside>
        </div>
      ) : null}

      <div className="flex min-h-screen min-w-0 flex-col">
        <InsecureBanner />
        <LoadBanner />
        <header className="sticky top-0 z-30 flex h-14 items-center gap-3 border-b border-line bg-paper/85 px-4 backdrop-blur-md sm:px-6 lg:px-8">
          <button
            type="button"
            className="-ml-1 inline-flex size-9 items-center justify-center rounded-control text-ink-soft hover:bg-sunken lg:hidden"
            aria-label={t("Open menu")}
            aria-expanded={open}
            onClick={() => setOpen(true)}
          >
            <Icon name="menu" size={20} />
          </button>
          <Link
            to="/"
            className="flex items-center gap-2 lg:hidden"
            aria-label={t("Dymini Panel overview")}
          >
            <DyminiPanelMark size={24} />
            <span className="text-[15px] font-semibold tracking-[-0.01em]">Dymini Panel</span>
          </Link>
          {active ? (
            <nav
              aria-label={t("Breadcrumb")}
              className="hidden items-center gap-1.5 text-sm lg:flex"
            >
              {active.parentLabel && active.parentTo && active.parentLabel !== active.label ? (
                <>
                  <Link
                    to={active.parentTo}
                    className="text-muted transition-colors hover:text-ink"
                  >
                    {t(active.parentLabel)}
                  </Link>
                  <Icon name="chevronRight" size={14} className="text-faint" />
                  <span className="font-medium text-ink">{t(active.label)}</span>
                </>
              ) : (
                <>
                  <span className="text-muted">{t(active.groupLabel)}</span>
                  <Icon name="chevronRight" size={14} className="text-faint" />
                  <span className="font-medium text-ink">{t(active.label)}</span>
                </>
              )}
            </nav>
          ) : null}
          <div className="ml-auto flex items-center gap-1.5">
            {incidentCount > 0 && pathname !== "/" ? (
              <Link
                to={badges.firingAlerts > 0 ? "/observe/alerts" : "/"}
                className="inline-flex h-8 items-center gap-1.5 rounded-full border border-danger-line bg-danger-soft px-2.5 text-xs font-medium text-danger transition-colors hover:bg-danger/15"
              >
                <span className="size-1.5 rounded-full bg-danger animate-live" aria-hidden="true" />
                <span className="hidden sm:inline">
                  {incidentCount === 1
                    ? t("{count} incident", { count: incidentCount })
                    : t("{count} incidents", { count: incidentCount })}
                </span>
                <span className="tabular-nums sm:hidden">{incidentCount}</span>
              </Link>
            ) : null}
            <PaletteButton onOpen={openPalette} />
            <ConnectionStatus />
            <ThemeToggle />
          </div>
        </header>
        <CommandPalette open={palette} onClose={closePalette} />
        <main
          id="main"
          className="mx-auto w-full max-w-[1440px] flex-1 space-y-6 px-4 py-5 sm:px-6 sm:py-6 lg:px-8"
        >
          {showSubNav && active?.section?.children ? (
            <SectionSubNav
              sectionLabel={active.section.label}
              items={active.section.children}
              badges={badges}
            />
          ) : null}
          <Suspense fallback={<PageSkeleton />}>
            <Outlet />
          </Suspense>
        </main>
      </div>
    </div>
  );
}

function SectionSubNav({
  sectionLabel,
  items,
  badges,
}: {
  sectionLabel: string;
  items: readonly NavChild[];
  badges: NavBadges;
}) {
  const t = useT();
  return (
    <nav
      aria-label={t("{section} navigation", { section: t(sectionLabel) })}
      className="-mt-1 flex items-center gap-1 overflow-x-auto border-b border-line pb-2.5"
    >
      {items.map((child) => {
        const badge = badgeForChild(child.to, badges);
        return (
          <NavLink
            key={child.to}
            to={child.to}
            end={child.end}
            className={({ isActive }) =>
              `inline-flex h-8.5 shrink-0 items-center gap-1.5 rounded-control px-3 text-[13px] transition-colors ${
                isActive
                  ? "bg-sunken font-medium text-ink shadow-[inset_0_0_0_1px_var(--line-strong)]"
                  : "text-muted hover:bg-sunken/60 hover:text-ink"
              }`
            }
          >
            {({ isActive }) => (
              <>
                <Icon
                  name={child.icon}
                  size={14}
                  className={isActive ? "text-pine" : "text-faint"}
                />
                <span>{t(child.label)}</span>
                {badge ? <BadgePill badge={badge} /> : null}
              </>
            )}
          </NavLink>
        );
      })}
    </nav>
  );
}

function Sidebar({
  collapsed = false,
  onToggleCollapse,
  onClose,
  badges,
  pathname,
}: {
  collapsed?: boolean;
  onToggleCollapse?: () => void;
  onClose?: () => void;
  badges: NavBadges;
  pathname: string;
}) {
  const t = useT();
  const [expanded, setExpanded] = useState<Record<string, boolean>>(readExpanded);

  const toggleSection = useCallback((id: string) => {
    setExpanded((prev) => {
      const next = { ...prev, [id]: !prev[id] };
      try {
        localStorage.setItem(EXPANDED_KEY, JSON.stringify(next));
      } catch {
        // Ignore storage restrictions.
      }
      return next;
    });
  }, []);

  return (
    <div className="flex h-full flex-col">
      <div
        className={`flex h-14 shrink-0 items-center border-b border-line ${
          collapsed ? "justify-center px-2" : "justify-between px-4"
        }`}
      >
        <Link
          to="/"
          className="flex items-center gap-2.5 overflow-hidden"
          aria-label={t("Dymini Panel overview")}
          title={collapsed ? "Dymini Panel" : undefined}
        >
          <DyminiPanelMark size={26} />
          {collapsed ? null : (
            <span className="truncate text-[15px] font-semibold tracking-[-0.01em] text-ink">
              Dymini Panel
            </span>
          )}
        </Link>
        {onClose ? (
          <button
            type="button"
            aria-label={t("Close menu")}
            className="inline-flex size-8 items-center justify-center rounded-control text-muted hover:bg-sunken hover:text-ink"
            onClick={onClose}
          >
            <Icon name="close" />
          </button>
        ) : onToggleCollapse && !collapsed ? (
          <button
            type="button"
            aria-label={t("Collapse sidebar")}
            title={t("Collapse sidebar")}
            className="inline-flex size-8 items-center justify-center rounded-control text-muted transition-colors hover:bg-sunken hover:text-ink"
            onClick={onToggleCollapse}
          >
            <Icon name="panelLeft" size={16} />
          </button>
        ) : null}
      </div>

      <nav
        aria-label={t("Main")}
        className={`flex-1 space-y-4 overflow-y-auto py-3 ${collapsed ? "px-2" : "px-3"}`}
      >
        {NAV_GROUPS.map((group) => (
          <div key={group.label}>
            {collapsed ? (
              <div className="mx-auto my-2 h-px w-6 bg-line" aria-hidden="true" />
            ) : (
              <p className="px-2.5 pb-1 text-[11px] font-semibold tracking-[0.04em] text-faint uppercase">
                {t(group.label)}
              </p>
            )}
            <ul className="space-y-0.5">
              {group.items.map((item) => {
                const sectionActive = matchesNavItem(item, pathname);
                const hasChildren = Boolean(item.children?.length);
                const isOpen =
                  !collapsed &&
                  hasChildren &&
                  (expanded[item.id] !== undefined ? expanded[item.id] : sectionActive);
                const sectionBadge = badgeForSection(item, badges);

                return (
                  <li key={item.id}>
                    <div className="relative flex items-center">
                      <NavLink
                        to={item.to}
                        end={item.to === "/"}
                        title={collapsed ? t(item.label) : undefined}
                        className={() =>
                          `group relative flex h-8.5 flex-1 items-center rounded-control text-[13.5px] transition-colors ${
                            collapsed ? "justify-center px-0" : "gap-2.5 px-2.5"
                          } ${
                            sectionActive
                              ? "bg-sunken font-medium text-ink before:absolute before:top-1.5 before:bottom-1.5 before:left-0 before:w-[2.5px] before:rounded-full before:bg-pine"
                              : "text-ink-soft hover:bg-sunken/60 hover:text-ink"
                          }`
                        }
                      >
                        <Icon
                          name={item.icon}
                          className={
                            sectionActive ? "text-pine" : "text-faint group-hover:text-ink-soft"
                          }
                        />
                        {collapsed ? null : (
                          <span className="min-w-0 flex-1 truncate">{t(item.label)}</span>
                        )}
                        {sectionBadge && (!isOpen || collapsed) ? (
                          <BadgePill badge={sectionBadge} compact={collapsed} />
                        ) : null}
                      </NavLink>
                      {!collapsed && hasChildren ? (
                        <button
                          type="button"
                          aria-label={t("Toggle {section} menu", { section: t(item.label) })}
                          aria-expanded={isOpen}
                          onClick={() => toggleSection(item.id)}
                          className="ml-0.5 inline-flex size-7 shrink-0 items-center justify-center rounded-control text-faint transition-colors hover:bg-sunken hover:text-ink"
                        >
                          <Icon
                            name="chevronRight"
                            size={13}
                            className={`transition-transform duration-150 ${isOpen ? "rotate-90" : ""}`}
                          />
                        </button>
                      ) : null}
                    </div>
                    {isOpen && item.children ? (
                      <ul className="mt-0.5 ml-4 space-y-0.5 border-l border-line pl-2.5">
                        {item.children.map((child) => {
                          const childActive = matchesNavChild(child, pathname);
                          const childBadge = badgeForChild(child.to, badges);
                          return (
                            <li key={child.to}>
                              <NavLink
                                to={child.to}
                                end={child.end}
                                className={() =>
                                  `group flex h-7.5 items-center gap-2 rounded-control px-2 text-[12.5px] transition-colors ${
                                    childActive
                                      ? "bg-sunken/90 font-medium text-ink"
                                      : "text-muted hover:bg-sunken/50 hover:text-ink"
                                  }`
                                }
                              >
                                <span
                                  aria-hidden="true"
                                  className={`size-1.5 shrink-0 rounded-full transition-colors ${
                                    childActive ? "bg-pine" : "bg-line-strong group-hover:bg-faint"
                                  }`}
                                />
                                <span className="min-w-0 flex-1 truncate">{t(child.label)}</span>
                                {childBadge ? <BadgePill badge={childBadge} /> : null}
                              </NavLink>
                            </li>
                          );
                        })}
                      </ul>
                    ) : null}
                  </li>
                );
              })}
            </ul>
          </div>
        ))}
      </nav>

      {onToggleCollapse && collapsed ? (
        <div className="flex justify-center border-t border-line py-2">
          <button
            type="button"
            aria-label={t("Expand sidebar")}
            title={t("Expand sidebar")}
            className="inline-flex size-9 items-center justify-center rounded-control text-muted transition-colors hover:bg-sunken hover:text-ink"
            onClick={onToggleCollapse}
          >
            <Icon name="panelLeft" size={16} />
          </button>
        </div>
      ) : null}
      <UserCard collapsed={collapsed} />
    </div>
  );
}

function UserCard({ collapsed = false }: { collapsed?: boolean }) {
  const t = useT();
  const { user, refresh } = useAuth();
  const [pending, setPending] = useState(false);

  async function logout() {
    setPending(true);
    try {
      await api("/api/v1/logout", { method: "POST" });
      setCsrf(null);
      await refresh();
    } finally {
      setPending(false);
    }
  }

  const name = user?.display_name || user?.email || "";
  if (collapsed) {
    return (
      <div className="flex shrink-0 flex-col items-center gap-1 border-t border-line p-2">
        <NavLink
          to="/account"
          title={name}
          className={({ isActive }) =>
            `inline-flex size-9 items-center justify-center rounded-control transition-colors hover:bg-sunken ${isActive ? "bg-sunken" : ""}`
          }
        >
          <Avatar name={name} size={28} />
        </NavLink>
      </div>
    );
  }

  return (
    <div className="flex shrink-0 items-center gap-2 border-t border-line p-3">
      <NavLink
        to="/account"
        className={({ isActive }) =>
          `flex min-w-0 flex-1 items-center gap-2.5 rounded-control p-1.5 transition-colors hover:bg-sunken ${isActive ? "bg-sunken" : ""}`
        }
      >
        <Avatar name={name} size={32} />
        <span className="min-w-0 leading-tight">
          <span className="block truncate text-sm font-medium text-ink">{name}</span>
          <span className="block truncate text-xs text-muted first-letter:uppercase">
            {user?.role ? t(user.role) : null}
          </span>
        </span>
      </NavLink>
      <button
        type="button"
        aria-label={t("Sign out")}
        title={t("Sign out")}
        disabled={pending}
        onClick={() => void logout()}
        className="inline-flex size-9 shrink-0 items-center justify-center rounded-control text-muted transition-colors hover:bg-sunken hover:text-ink disabled:opacity-55"
      >
        <Icon name="logout" />
      </button>
    </div>
  );
}

function ThemeToggle() {
  const t = useT();
  const dark = useDarkTheme();
  const label = dark ? t("Use light theme") : t("Use dark theme");
  return (
    <button
      type="button"
      aria-label={label}
      title={label}
      className="inline-flex size-9 items-center justify-center rounded-control text-ink-soft transition-colors hover:bg-sunken hover:text-ink"
      onClick={() => setDarkTheme(!dark)}
    >
      <Icon name={dark ? "sun" : "moon"} size={18} />
    </button>
  );
}

function PageSkeleton() {
  const t = useT();
  return (
    <div className="space-y-6" aria-busy="true" aria-label={t("Loading")}>
      <div className="space-y-2">
        <Skeleton className="h-7 w-48" />
        <Skeleton className="h-4 w-80 max-w-full" />
      </div>
      <Skeleton className="h-48 w-full rounded-card" />
      <Skeleton className="h-32 w-full rounded-card" />
    </div>
  );
}
