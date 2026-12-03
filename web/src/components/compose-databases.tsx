import { useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { Link } from "react-router-dom";
import { api } from "../api";
import { useAuth } from "../auth";
import { errorMessage } from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";
import { Badge, buttonClass, Skeleton } from "./ui";

export type ComposeComponent = Schemas["ComposeComponent"];

export function composeComponentsKey(stackId: string) {
  return ["compose-components", stackId];
}

export function useComposeComponents(stackId: string, enabled = true) {
  return useQuery({
    queryKey: composeComponentsKey(stackId),
    queryFn: () => api<ComposeComponent[]>(`/api/v1/services/${stackId}/stack/components`),
    enabled,
    refetchInterval: enabled ? 15_000 : false,
  });
}

export function composeDatabasePath(stackId: string, component: string) {
  return `/services/${stackId}/compose/database?component=${encodeURIComponent(component)}`;
}

export function ComposeDatabaseLink({
  stackId,
  component,
}: {
  stackId: string;
  component: ComposeComponent;
}) {
  const t = useT();
  const { user } = useAuth();
  if (!component.database && !component.detached_service_id && user?.role !== "admin") return null;
  const connected = Boolean(component.database || component.detached_service_id);
  return (
    <Link
      to={component.detached_service_id
        ? `/services/${component.detached_service_id}?tab=db_health`
        : composeDatabasePath(stackId, component.name)}
      className={buttonClass({ variant: "secondary", size: "sm" })}
      aria-label={t(
        connected ? "Open database for {name}" : "Connect database for {name}",
        { name: component.name },
      )}
    >
      {connected
        ? t("Open Database")
        : component.suggested_engine
          ? t("Connect database")
          : t("Configure as database")}
    </Link>
  );
}

export function ProjectComposeComponents({ stackId }: { stackId: string }) {
  const t = useT();
  const [open, setOpen] = useState(false);
  const components = useComposeComponents(stackId, open);
  return (
    <details onToggle={(event) => setOpen(event.currentTarget.open)} className="px-5 pb-3 sm:px-6">
      <summary className="ml-12 w-fit cursor-pointer rounded-control text-[13px] font-medium text-muted hover:text-ink">
        {t("Compose services")}
      </summary>
      {open && (
        <div className="mt-2 border-l border-line pl-3 sm:ml-12">
          {components.isPending && <Skeleton className="h-9 w-full" />}
          {components.isError && (
            <p className="py-2 text-sm text-danger">
              {errorMessage(components.error, t("Could not load Compose services"))}
            </p>
          )}
          {components.data?.length === 0 && (
            <p className="py-2 text-sm text-muted">{t("No Compose services loaded yet")}</p>
          )}
          {components.data && (
            <ul className="divide-y divide-line">
              {components.data.map((component) => (
                <li key={component.name} className="flex flex-wrap items-center justify-between gap-2 py-2">
                  <div className="min-w-0">
                    <div className="flex flex-wrap items-center gap-2">
                      {component.present ? (
                        <Link
                          className="break-all text-sm font-medium text-ink hover:text-pine hover:underline"
                          to={`/services/${stackId}?tab=logs&compose_service=${encodeURIComponent(component.name)}`}
                        >
                          {component.name}
                        </Link>
                      ) : (
                        <span className="break-all text-sm font-medium text-muted">{component.name}</span>
                      )}
                      {component.database || component.suggested_engine ? (
                        <Badge value={component.database?.engine ?? component.suggested_engine ?? ""} tone="outline" />
                      ) : null}
                      {!component.present && (
                        <Badge
                          value={component.detached_service_id ? t("Standalone database") : t("Removed from Compose")}
                          tone={component.detached_service_id ? "outline" : "warning"}
                        />
                      )}
                    </div>
                    {component.image && <p className="break-all font-mono text-xs text-muted">{component.image}</p>}
                  </div>
                  {(component.database || component.suggested_engine) && (
                    <ComposeDatabaseLink stackId={stackId} component={component} />
                  )}
                </li>
              ))}
            </ul>
          )}
        </div>
      )}
    </details>
  );
}
