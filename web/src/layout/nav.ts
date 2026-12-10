import type { IconName } from "../components/icons";
import { msg } from "../i18n";

export interface NavChild {
  readonly to: string;
  readonly label: string;
  readonly icon: IconName;
  /** Exact match only (used for index sub-routes like `/projects`, `/security`, `/system`). */
  readonly end?: boolean;
}

export interface NavItem {
  readonly id: string;
  readonly to: string;
  readonly label: string;
  readonly icon: IconName;
  /** Route prefixes belonging to this Level-1 section. */
  readonly matchPrefixes?: readonly string[];
  /** Level-2 sub-pages under this Level-1 section. */
  readonly children?: readonly NavChild[];
}

export interface NavGroup {
  readonly label: string;
  readonly items: readonly NavItem[];
}

/**
 * Two-tier sidebar navigation: 9 Level-1 domains with Level-2 sub-pages.
 * The command palette and section sub-nav read from this single source of truth.
 */
export const NAV_GROUPS: readonly NavGroup[] = [
  {
    label: msg("Workspace"),
    items: [
      {
        id: "overview",
        to: "/",
        label: msg("Overview"),
        icon: "overview",
      },
      {
        id: "projects",
        to: "/projects",
        label: msg("Projects"),
        icon: "folder",
        matchPrefixes: ["/projects", "/services/"],
        children: [
          { to: "/projects", label: msg("Projects"), icon: "folder", end: true },
          { to: "/projects/databases", label: msg("Databases"), icon: "database" },
          { to: "/projects/templates", label: msg("Templates"), icon: "layers" },
          { to: "/projects/plugins", label: msg("Plugins"), icon: "box" },
        ],
      },
      {
        id: "infrastructure",
        to: "/infrastructure/servers",
        label: msg("Infrastructure"),
        icon: "server",
        matchPrefixes: ["/infrastructure", "/git"],
        children: [
          { to: "/infrastructure/servers", label: msg("Servers"), icon: "server" },
          { to: "/infrastructure/builders", label: msg("Builders"), icon: "box" },
          { to: "/infrastructure/git", label: msg("Git providers"), icon: "git" },
          { to: "/infrastructure/registries", label: msg("Registries"), icon: "box" },
        ],
      },
    ],
  },
  {
    label: msg("Operations"),
    items: [
      {
        id: "observe",
        to: "/observe/monitoring",
        label: msg("Observe"),
        icon: "activity",
        matchPrefixes: ["/observe"],
        children: [
          { to: "/observe/monitoring", label: msg("Monitoring"), icon: "activity" },
          { to: "/observe/statistics", label: msg("Statistics"), icon: "activity" },
          { to: "/observe/load", label: msg("Load"), icon: "gauge" },
          { to: "/observe/logs", label: msg("Logs"), icon: "logs" },
          { to: "/observe/alerts", label: msg("Alerts"), icon: "bell" },
        ],
      },
      {
        id: "storage",
        to: "/storage/s3",
        label: msg("Storage"),
        icon: "bucket",
        matchPrefixes: ["/storage"],
        children: [
          { to: "/storage/s3", label: msg("S3 destinations"), icon: "bucket" },
          { to: "/storage/images", label: msg("Dymini Panel Image"), icon: "box" },
          { to: "/storage/backups", label: msg("Archive backups"), icon: "archive" },
        ],
      },
    ],
  },
  {
    label: msg("Edge & security"),
    items: [
      {
        id: "network",
        to: "/network/domains",
        label: msg("Network"),
        icon: "globe",
        matchPrefixes: ["/network"],
        children: [
          { to: "/network/domains", label: msg("Domains"), icon: "globe" },
          { to: "/network/static-pages", label: msg("Static pages"), icon: "globe" },
          { to: "/network/certificates", label: msg("Certificates"), icon: "lock" },
          { to: "/network/cache", label: msg("Cache"), icon: "zap" },
        ],
      },
      {
        id: "security",
        to: "/security",
        label: msg("Security"),
        icon: "shield",
        matchPrefixes: ["/security"],
        children: [
          { to: "/security", label: msg("Overview"), icon: "shield", end: true },
          { to: "/security/rate-limits", label: msg("Rate limits"), icon: "sliders" },
          { to: "/security/cloudflare", label: msg("Cloudflare"), icon: "globe" },
          { to: "/security/ssl", label: msg("SSL & TLS"), icon: "lock" },
          { to: "/security/checks", label: msg("Exposure checks"), icon: "alert" },
        ],
      },
    ],
  },
  {
    label: msg("Administration"),
    items: [
      {
        id: "access",
        to: "/access-control/users",
        label: msg("Access & IAM"),
        icon: "users",
        matchPrefixes: ["/access-control", "/mcp/consent"],
        children: [
          { to: "/access-control/users", label: msg("Users"), icon: "users" },
          { to: "/access-control/portal", label: msg("Dymini Panel Access"), icon: "lock" },
          { to: "/access-control/tokens", label: msg("API tokens"), icon: "key" },
          { to: "/access-control/agents", label: msg("AI agents"), icon: "command" },
          { to: "/access-control/audit", label: msg("Audit log"), icon: "history" },
        ],
      },
      {
        id: "system",
        to: "/system",
        label: msg("System"),
        icon: "settings",
        matchPrefixes: ["/system"],
        children: [
          { to: "/system", label: msg("Overview & updates"), icon: "settings", end: true },
          { to: "/system/health", label: msg("Health check"), icon: "shield" },
          { to: "/system/backups", label: msg("Backups"), icon: "archive" },
          { to: "/system/edge-proxy", label: msg("Edge proxy"), icon: "globe" },
        ],
      },
    ],
  },
];

export const ALL_NAV_ITEMS: readonly (NavItem & { groupLabel: string })[] = NAV_GROUPS.flatMap(
  (group) => group.items.map((item) => ({ ...item, groupLabel: group.label })),
);

export function matchesNavItem(item: NavItem, pathname: string): boolean {
  if (item.to === "/") {
    return pathname === "/";
  }
  if (item.matchPrefixes?.length) {
    return item.matchPrefixes.some((prefix) =>
      prefix.endsWith("/")
        ? pathname.startsWith(prefix)
        : pathname === prefix || pathname.startsWith(`${prefix}/`),
    );
  }
  return pathname === item.to || pathname.startsWith(`${item.to}/`);
}

export function matchesNavChild(child: NavChild, pathname: string): boolean {
  if (child.end) {
    return pathname === child.to;
  }
  return pathname === child.to || pathname.startsWith(`${child.to}/`);
}

export interface ActiveLocation {
  groupLabel: string;
  section?: NavItem;
  child?: NavChild;
  label: string;
  parentLabel?: string;
  parentTo?: string;
}

export function resolveLocation(pathname: string): ActiveLocation | null {
  if (pathname.startsWith("/services/")) {
    const projects = ALL_NAV_ITEMS.find((item) => item.id === "projects");
    return {
      groupLabel: msg("Workspace"),
      section: projects,
      label: msg("Service"),
      parentLabel: msg("Projects"),
      parentTo: "/projects",
    };
  }
  if (pathname === "/account") {
    return {
      groupLabel: msg("You"),
      label: msg("Account"),
    };
  }
  for (const item of ALL_NAV_ITEMS) {
    if (!matchesNavItem(item, pathname)) {
      continue;
    }
    if (item.children) {
      const child = item.children.find((entry) => matchesNavChild(entry, pathname));
      if (child) {
        return {
          groupLabel: item.groupLabel,
          section: item,
          child,
          label: child.label,
          parentLabel: item.label,
          parentTo: item.to,
        };
      }
    }
    return {
      groupLabel: item.groupLabel,
      section: item,
      label: item.label,
    };
  }
  return null;
}
