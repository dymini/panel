import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useMemo, useState, type FormEvent } from "react";
import { toast } from "sonner";
import { api, ApiError } from "../api";
import { MetricCell, MetricStrip } from "../components/ops-ui";
import {
  Badge,
  Button,
  Card,
  DataTable,
  Dialog,
  Empty,
  Field,
  Select,
  Td,
  TextInput,
  Th,
} from "../components/ui";
import { formatTime } from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";

type Rule = Schemas["RateLimitView"];
const HTTP_METHODS = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"] as const;
const WINDOW_PRESETS = [
  { label: "10s", value: "10" },
  { label: "1m", value: "60" },
  { label: "5m", value: "300" },
  { label: "1h", value: "3600" },
] as const;

interface RuleFormState {
  name: string;
  enabled: boolean;
  host: string;
  pathPrefix: string;
  methods: string[];
  limitCount: string;
  windowSecs: string;
  burst: string;
  keyKind: "ip" | "header";
  headerName: string;
}

const EMPTY_FORM: RuleFormState = {
  name: "",
  enabled: true,
  host: "",
  pathPrefix: "/",
  methods: [],
  limitCount: "60",
  windowSecs: "60",
  burst: "0",
  keyKind: "ip",
  headerName: "",
};

function ruleToForm(rule: Rule): RuleFormState {
  return {
    name: rule.name,
    enabled: rule.enabled,
    host: rule.host ?? "",
    pathPrefix: rule.path_prefix || "/",
    methods: rule.methods ?? [],
    limitCount: String(rule.limit_count),
    windowSecs: String(rule.window_secs),
    burst: String(rule.burst ?? 0),
    keyKind: rule.key_kind === "header" ? "header" : "ip",
    headerName: rule.header_name ?? "",
  };
}

function formToPayload(form: RuleFormState) {
  return {
    name: form.name.trim(),
    enabled: form.enabled,
    host: form.host.trim() || undefined,
    path_prefix: form.pathPrefix.trim() || "/",
    methods: form.methods.length > 0 ? form.methods : [],
    limit_count: Number(form.limitCount),
    window_secs: Number(form.windowSecs),
    burst: Number(form.burst || 0),
    key_kind: form.keyKind,
    header_name: form.keyKind === "header" ? form.headerName.trim() || undefined : undefined,
  };
}

export function SecurityRateLimitsPage() {
  const t = useT();
  const queryClient = useQueryClient();
  const [search, setSearch] = useState("");
  const [editing, setEditing] = useState<Rule | null>(null);
  const [form, setForm] = useState<RuleFormState>(EMPTY_FORM);
  const [deleting, setDeleting] = useState<Rule | null>(null);

  const rules = useQuery({
    queryKey: ["rate-limits"],
    queryFn: () => api<Rule[]>("/api/v1/security/rate-limits"),
  });
  const stats = useQuery({
    queryKey: ["rate-limit-stats"],
    queryFn: () => api<Schemas["RateLimitStat"][]>("/api/v1/security/rate-limits/stats"),
  });
  const edge = useQuery({
    queryKey: ["security-edge"],
    queryFn: () => api<Schemas["EdgeStats"]>("/api/v1/security/edge"),
  });

  const invalidate = async () => {
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ["rate-limits"] }),
      queryClient.invalidateQueries({ queryKey: ["rate-limit-stats"] }),
      queryClient.invalidateQueries({ queryKey: ["security-overview"] }),
      queryClient.invalidateQueries({ queryKey: ["security-edge"] }),
    ]);
  };

  const saveRule = useMutation({
    mutationFn: (payload: { id?: string; body: ReturnType<typeof formToPayload> }) =>
      api(payload.id ? `/api/v1/security/rate-limits/${payload.id}` : "/api/v1/security/rate-limits", {
        method: payload.id ? "PATCH" : "POST",
        body: JSON.stringify(payload.body),
      }),
    onSuccess: async () => {
      toast.success(editing ? t("Rate limit updated") : t("Rate limit saved"));
      setEditing(null);
      setForm(EMPTY_FORM);
      await invalidate();
    },
    onError: (error) =>
      toast.error(error instanceof ApiError ? error.message : t("Could not save the rate limit")),
  });

  const toggleRule = useMutation({
    mutationFn: (rule: Rule) =>
      api(`/api/v1/security/rate-limits/${rule.id}`, {
        method: "PATCH",
        body: JSON.stringify({
          name: rule.name,
          enabled: !rule.enabled,
          host: rule.host || undefined,
          path_prefix: rule.path_prefix || "/",
          methods: rule.methods,
          limit_count: rule.limit_count,
          window_secs: rule.window_secs,
          burst: rule.burst,
          key_kind: rule.key_kind,
          header_name: rule.header_name || undefined,
        }),
      }),
    onSuccess: async () => {
      toast.success(t("Rate limit updated"));
      await invalidate();
    },
    onError: (error) =>
      toast.error(error instanceof ApiError ? error.message : t("Could not save the rate limit")),
  });

  const deleteRule = useMutation({
    mutationFn: (id: string) => api(`/api/v1/security/rate-limits/${id}`, { method: "DELETE" }),
    onSuccess: async () => {
      toast.success(t("Rate limit deleted"));
      setDeleting(null);
      await invalidate();
    },
    onError: (error) =>
      toast.error(error instanceof ApiError ? error.message : t("Could not delete the rate limit")),
  });

  const allRules = rules.data ?? [];
  const enabledCount = allRules.filter((r) => r.enabled).length;
  const totalAllowed = (stats.data ?? []).reduce((sum, s) => sum + s.allowed, 0);
  const totalBlocked = (stats.data ?? []).reduce((sum, s) => sum + s.blocked, 0);
  const blockRate =
    totalAllowed + totalBlocked > 0
      ? ((totalBlocked / (totalAllowed + totalBlocked)) * 100).toFixed(1)
      : "0.0";

  const filteredRules = useMemo(() => {
    const q = search.trim().toLowerCase();
    if (!q) return allRules;
    return allRules.filter(
      (r) =>
        r.name.toLowerCase().includes(q) ||
        (r.host ?? "").toLowerCase().includes(q) ||
        r.path_prefix.toLowerCase().includes(q),
    );
  }, [allRules, search]);

  const ruleNameById = useMemo(
    () => new Map(allRules.map((r) => [r.id, r.name])),
    [allRules],
  );

  const toggleMethod = (method: string) => {
    setForm((prev) => ({
      ...prev,
      methods: prev.methods.includes(method)
        ? prev.methods.filter((m) => m !== method)
        : [...prev.methods, method],
    }));
  };

  return (
    <>
      <div>
        <h1 className="text-2xl font-semibold">{t("Rate limits")}</h1>
        <p className="mt-1 text-sm text-muted">
          {t(
            "A rule with no hostname applies to every app domain. The panel and the Access portal are not limited, so you cannot lock yourself out.",
          )}
        </p>
      </div>

      <MetricStrip columns={4}>
        <MetricCell
          label={t("Active rules")}
          value={enabledCount}
          suffix={`/ ${allRules.length}`}
          loading={rules.isPending}
          tone={enabledCount > 0 ? "pine" : "default"}
          caption={t("{count} disabled", { count: allRules.length - enabledCount })}
        />
        <MetricCell
          label={t("Allowed (24h)")}
          value={totalAllowed.toLocaleString()}
          loading={stats.isPending}
          caption={t("Requests passing rate limits")}
        />
        <MetricCell
          label={t("Blocked (24h)")}
          value={totalBlocked.toLocaleString()}
          loading={stats.isPending}
          tone={totalBlocked > 0 ? "warning" : "default"}
          caption={t("{pct}% block rate", { pct: blockRate })}
        />
        <MetricCell
          label={t("Recent blocks")}
          value={(edge.data?.recent_blocks ?? []).length}
          loading={edge.isPending}
          caption={t("Latest blocked events recorded")}
        />
      </MetricStrip>

      <Card
        title={t("Configured rules")}
        description={t("Rules are evaluated at the edge proxy by client IP or custom HTTP header.")}
        actions={
          <TextInput
            value={search}
            onChange={(event) => setSearch(event.target.value)}
            placeholder={t("Filter by name, host, or path…")}
            className="w-56"
          />
        }
      >
        {rules.isPending ? (
          <p className="text-sm text-muted">{t("Loading…")}</p>
        ) : filteredRules.length === 0 ? (
          <Empty>
            {allRules.length === 0
              ? t("No rate limit rules configured yet.")
              : t("No rules match the current filter.")}
          </Empty>
        ) : (
          <DataTable
            head={
              <>
                <Th>{t("Rule")}</Th>
                <Th>{t("Scope")}</Th>
                <Th>{t("Limit")}</Th>
                <Th>{t("Key")}</Th>
                <Th>{t("24h traffic")}</Th>
                <Th>{t("Actions")}</Th>
              </>
            }
          >
            {filteredRules.map((rule) => {
                const stat = stats.data?.find((item) => item.rule_id === rule.id);
                return (
                  <tr key={rule.id}>
                    <Td>
                      <div className="flex items-center gap-2">
                        <span className="font-medium text-ink">{rule.name}</span>
                        <Badge value={rule.enabled ? "enabled" : "disabled"} />
                      </div>
                    </Td>
                    <Td className="text-xs">
                      <div className="font-mono text-ink">
                        {rule.host || t("all app domains")}
                        {rule.path_prefix && rule.path_prefix !== "/" ? rule.path_prefix : ""}
                      </div>
                      <div className="mt-0.5 text-muted">
                        {rule.methods.length > 0 ? rule.methods.join(", ") : t("All HTTP methods")}
                      </div>
                    </Td>
                    <Td className="text-xs tabular-nums">
                      <div className="font-medium text-ink">
                        {rule.limit_count} / {rule.window_secs}s
                      </div>
                      {rule.burst > 0 ? (
                        <div className="text-muted">{t("Burst +{count}", { count: rule.burst })}</div>
                      ) : null}
                    </Td>
                    <Td className="font-mono text-xs">
                      {rule.key_kind === "header"
                        ? `${t("Header")}: ${rule.header_name || "—"}`
                        : t("Client IP")}
                    </Td>
                    <Td className="text-xs tabular-nums">
                      {stat ? (
                        <div>
                          <span className="text-pine">
                            {t("{count} ok", { count: stat.allowed })}
                          </span>{" "}
                          ·{" "}
                          <span className={stat.blocked > 0 ? "font-medium text-danger" : "text-muted"}>
                            {t("{count} blocked", { count: stat.blocked })}
                          </span>
                        </div>
                      ) : (
                        <span className="text-muted">—</span>
                      )}
                    </Td>
                    <Td>
                      <div className="flex flex-wrap gap-1.5">
                        <Button
                          quiet
                          size="sm"
                          disabled={toggleRule.isPending}
                          onClick={() => toggleRule.mutate(rule)}
                        >
                          {rule.enabled ? t("Disable") : t("Enable")}
                        </Button>
                        <Button
                          quiet
                          size="sm"
                          onClick={() => {
                            setEditing(rule);
                            setForm(ruleToForm(rule));
                          }}
                        >
                          {t("Edit")}
                        </Button>
                        <Button
                          quiet
                          size="sm"
                          onClick={() => setDeleting(rule)}
                        >
                          {t("Delete")}
                        </Button>
                      </div>
                    </Td>
                  </tr>
                );
              })}
          </DataTable>
        )}
      </Card>

      <Card
        title={editing ? t("Edit rate limit: {name}", { name: editing.name }) : t("Add rate limit rule")}
        description={t(
          "Match requests by hostname, path prefix, and HTTP method, then throttle by client IP or request header.",
        )}
        actions={
          editing ? (
            <Button
              quiet
              size="sm"
              onClick={() => {
                setEditing(null);
                setForm(EMPTY_FORM);
              }}
            >
              {t("Cancel edit")}
            </Button>
          ) : null
        }
      >
        <form
          className="space-y-4"
          onSubmit={(event: FormEvent) => {
            event.preventDefault();
            saveRule.mutate({ id: editing?.id, body: formToPayload(form) });
          }}
        >
          <div className="grid gap-3 md:grid-cols-3">
            <Field label={t("Name")}>
              <TextInput
                required
                placeholder={t("e.g. Login protection")}
                value={form.name}
                onChange={(event) => setForm((prev) => ({ ...prev, name: event.target.value }))}
              />
            </Field>
            <Field label={t("Hostname")} hint={t("Blank applies to every app.")}>
              <TextInput
                placeholder="api.example.com"
                value={form.host}
                onChange={(event) => setForm((prev) => ({ ...prev, host: event.target.value }))}
              />
            </Field>
            <Field label={t("Path prefix")} hint={t("Starts with /, such as /api/auth.")}>
              <TextInput
                placeholder="/"
                value={form.pathPrefix}
                onChange={(event) => setForm((prev) => ({ ...prev, pathPrefix: event.target.value }))}
              />
            </Field>
          </div>

          <div className="grid gap-3 md:grid-cols-4">
            <Field label={t("Requests")}>
              <TextInput
                type="number"
                min={1}
                required
                value={form.limitCount}
                onChange={(event) => setForm((prev) => ({ ...prev, limitCount: event.target.value }))}
              />
            </Field>
            <Field
              label={t("Window (seconds)")}
              hint={
                <span className="inline-flex gap-1.5">
                  {WINDOW_PRESETS.map((preset) => (
                    <button
                      key={preset.value}
                      type="button"
                      onClick={() => setForm((prev) => ({ ...prev, windowSecs: preset.value }))}
                      className="underline hover:text-ink"
                    >
                      {preset.label}
                    </button>
                  ))}
                </span>
              }
            >
              <TextInput
                type="number"
                min={1}
                required
                value={form.windowSecs}
                onChange={(event) => setForm((prev) => ({ ...prev, windowSecs: event.target.value }))}
              />
            </Field>
            <Field label={t("Burst")} hint={t("Extra requests allowed above the steady rate.")}>
              <TextInput
                type="number"
                min={0}
                value={form.burst}
                onChange={(event) => setForm((prev) => ({ ...prev, burst: event.target.value }))}
              />
            </Field>
            <Field label={t("Rate limit key")}>
              <Select
                value={form.keyKind}
                onChange={(event) =>
                  setForm((prev) => ({
                    ...prev,
                    keyKind: event.target.value === "header" ? "header" : "ip",
                  }))
                }
              >
                <option value="ip">{t("Client IP")}</option>
                <option value="header">{t("HTTP header")}</option>
              </Select>
            </Field>
          </div>

          {form.keyKind === "header" ? (
            <div className="max-w-sm">
              <Field label={t("Header name")} hint={t("Such as X-API-Key or X-Forwarded-For.")}>
                <TextInput
                  required
                  placeholder="X-API-Key"
                  value={form.headerName}
                  onChange={(event) =>
                    setForm((prev) => ({ ...prev, headerName: event.target.value }))
                  }
                />
              </Field>
            </div>
          ) : null}

          <div className="space-y-1.5">
            <p className="text-xs font-medium text-ink-soft">
              {t("HTTP methods (leave unchecked to match all methods)")}
            </p>
            <div className="flex flex-wrap gap-2">
              {HTTP_METHODS.map((method) => {
                const checked = form.methods.includes(method);
                return (
                  <label
                    key={method}
                    className={`inline-flex cursor-pointer items-center gap-1.5 rounded-control border px-2.5 py-1 text-xs font-medium transition-colors ${
                      checked
                        ? "border-pine bg-sunken text-ink"
                        : "border-line bg-surface text-muted hover:border-line-strong"
                    }`}
                  >
                    <input
                      type="checkbox"
                      checked={checked}
                      onChange={() => toggleMethod(method)}
                      className="sr-only"
                    />
                    {method}
                  </label>
                );
              })}
            </div>
          </div>

          <label className="flex items-center gap-2 text-sm">
            <input
              type="checkbox"
              checked={form.enabled}
              onChange={(event) => setForm((prev) => ({ ...prev, enabled: event.target.checked }))}
            />
            {t("Rule enabled")}
          </label>

          <div className="flex flex-wrap gap-2">
            <Button type="submit" disabled={saveRule.isPending}>
              {editing ? t("Save changes") : t("Add rule")}
            </Button>
            {editing ? (
              <Button
                type="button"
                quiet
                onClick={() => {
                  setEditing(null);
                  setForm(EMPTY_FORM);
                }}
              >
                {t("Cancel")}
              </Button>
            ) : null}
          </div>
        </form>
      </Card>

      <Card
        title={t("Recent blocks")}
        description={t("Requests stopped by shared rate limits in the last 24 hours.")}
      >
        {(edge.data?.recent_blocks ?? []).length === 0 ? (
          <Empty>{t("No blocked requests yet.")}</Empty>
        ) : (
          <DataTable
            head={
              <>
                <Th>{t("Time")}</Th>
                <Th>{t("Rule")}</Th>
                <Th>{t("Hostname")}</Th>
                <Th>{t("Path")}</Th>
                <Th>{t("Client IP")}</Th>
              </>
            }
          >
            {(edge.data?.recent_blocks ?? []).map((block) => (
              <tr key={`${block.created_at}-${block.ip}-${block.path}`}>
                <Td className="whitespace-nowrap text-xs text-muted">{formatTime(block.created_at)}</Td>
                <Td className="text-xs font-medium">{ruleNameById.get(block.rule_id) ?? block.rule_id}</Td>
                <Td className="font-mono text-xs">{block.host}</Td>
                <Td className="font-mono text-xs">{block.path}</Td>
                <Td className="font-mono text-xs">{block.ip}</Td>
              </tr>
            ))}
          </DataTable>
        )}
      </Card>

      {deleting ? (
        <Dialog
          open
          onClose={() => {
            if (!deleteRule.isPending) setDeleting(null);
          }}
          title={t("Delete rate limit?")}
        >
          <p className="mb-4 text-sm text-muted">
            {t("Remove rate limit “{name}”? Traffic will no longer be throttled by this rule.", {
              name: deleting.name,
            })}
          </p>
          <div className="flex justify-end gap-2">
            <Button quiet disabled={deleteRule.isPending} onClick={() => setDeleting(null)}>
              {t("Cancel")}
            </Button>
            <Button
              variant="danger"
              disabled={deleteRule.isPending}
              onClick={() => deleteRule.mutate(deleting.id)}
            >
              {t("Delete")}
            </Button>
          </div>
        </Dialog>
      ) : null}
    </>
  );
}
