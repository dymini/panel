import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";
import { Link } from "react-router-dom";
import { toast } from "sonner";
import { api } from "../api";
import { errorMessage, formatBytes, formatDuration, formatTime } from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";
import { Icon } from "./icons";
import { Alert, Badge, Button, Card, Dialog, Empty, Field, Select, Skeleton, TextInput } from "./ui";

type Verification = Schemas["StorageBackupVerification"];

function formatLabel(format: string | null | undefined, t: ReturnType<typeof useT>): string {
  switch (format) {
    case "panel_backup":
      return t("Panel backup archive");
    case "panel_settings":
      return t("Panel settings export");
    case "postgres_dump":
      return t("PostgreSQL dump");
    case "sql_dump":
      return t("SQL dump");
    case "tar_archive":
      return t("TAR archive");
    case "redis_archive":
      return t("Redis snapshot archive");
    case "mongo_archive":
      return t("MongoDB archive");
    case "json":
      return t("JSON document");
    case "binary_archive":
      return t("Archive");
    default:
      return format ?? "—";
  }
}

function durationMs(v: Verification): number | null {
  if (!v.finished_at) return null;
  const start = Date.parse(v.started_at);
  const end = Date.parse(v.finished_at);
  if (Number.isNaN(start) || Number.isNaN(end)) return null;
  return Math.max(0, end - start);
}

export function StorageVerificationReport({
  verification,
  destinationName,
  onReverify,
  busy,
}: {
  verification: Verification;
  destinationName?: string;
  onReverify?: () => void;
  busy?: boolean;
}) {
  const t = useT();
  const details =
    verification.details && typeof verification.details === "object"
      ? (verification.details as Record<string, unknown>)
      : null;
  const elapsed = durationMs(verification);
  const dumpEntries = typeof details?.dump_entries === "number" ? details.dump_entries : null;
  const entryCount = typeof details?.entry_count === "number" ? details.entry_count : null;
  const uncompressed =
    typeof details?.uncompressed_bytes === "number" ? details.uncompressed_bytes : null;
  const panelVersion =
    typeof details?.dymini_panel_version === "string" ? details.dymini_panel_version : null;
  const migration = typeof details?.migration === "number" ? details.migration : null;
  const dialect = typeof details?.dialect === "string" ? details.dialect : null;

  return (
    <div className="min-w-0 space-y-2.5 rounded-lg border border-line bg-surface p-4 text-sm">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <Badge value={verification.status} />
          {verification.detected_format ? (
            <Badge value={formatLabel(verification.detected_format, t)} tone="neutral" />
          ) : null}
          {verification.encrypted != null ? (
            <Badge
              value={verification.encrypted ? "encrypted" : "unencrypted"}
              tone={verification.encrypted ? "success" : "warning"}
            />
          ) : null}
          {verification.compression ? (
            <Badge value={verification.compression} tone="neutral" />
          ) : null}
        </div>
        <div className="flex flex-wrap items-center gap-2 text-xs text-muted">
          {destinationName ? <span className="font-medium">{destinationName}</span> : null}
          <span>{formatTime(verification.finished_at ?? verification.started_at)}</span>
          {elapsed != null ? <span>· {formatDuration(elapsed)}</span> : null}
          {onReverify ? (
            <Button quiet size="sm" disabled={busy} onClick={onReverify}>
              {t("Re-verify")}
            </Button>
          ) : null}
        </div>
      </div>

      <p className="break-all font-mono text-xs text-ink">{verification.object_key}</p>

      {verification.status === "running" ? (
        <p className="text-xs text-muted">
          {t("Downloading from storage and verifying checksum, decryption, and archive contents…")}
        </p>
      ) : null}

      {verification.error ? (
        <Alert tone="error">{verification.error}</Alert>
      ) : null}

      {verification.status === "succeeded" ? (
        <div className="flex flex-wrap gap-x-4 gap-y-1 rounded-control bg-paper px-3 py-2 text-xs text-muted">
          {verification.size_bytes != null ? (
            <span>
              {t("Stored size")}: <strong className="text-ink">{formatBytes(verification.size_bytes)}</strong>
            </span>
          ) : null}
          {uncompressed != null ? (
            <span>
              {t("Uncompressed")}: <strong className="text-ink">{formatBytes(uncompressed)}</strong>
            </span>
          ) : null}
          {panelVersion ? (
            <span>
              Dymini Panel: <strong className="text-ink">v{panelVersion}</strong>
              {migration != null ? ` (schema ${migration})` : ""}
            </span>
          ) : null}
          {dumpEntries != null ? (
            <span>
              pg_restore --list: <strong className="text-ink">{t("{count} TOC items", { count: dumpEntries })}</strong>
            </span>
          ) : null}
          {entryCount != null ? (
            <span>
              {t("Archive entries")}: <strong className="text-ink">{entryCount.toLocaleString()}</strong>
            </span>
          ) : null}
          {dialect ? (
            <span>
              {t("SQL dialect")}: <strong className="text-ink">{dialect}</strong>
            </span>
          ) : null}
        </div>
      ) : null}

      {verification.sha256 ? (
        <p className="break-all font-mono text-[11px] text-muted">sha256 {verification.sha256}</p>
      ) : null}

      {details ? (
        <details className="text-xs">
          <summary className="cursor-pointer py-1 font-medium text-muted hover:text-ink">
            {t("Verification details")}
          </summary>
          <pre className="mt-2 max-h-64 overflow-auto rounded-control border border-line bg-paper p-3 whitespace-pre-wrap break-all font-mono text-[11px]">
            {JSON.stringify(details, null, 2)}
          </pre>
        </details>
      ) : null}
    </div>
  );
}

/**
 * Full workspace panel for browsing an S3 storage repository and verifying any
 * backup object stored in it (including orphaned backups or archives from
 * another server).
 */
export function StorageBackupVerifier() {
  const t = useT();
  const queryClient = useQueryClient();
  const destinations = useQuery({
    queryKey: ["s3-destinations"],
    queryFn: () => api<Schemas["DestinationView"][]>("/api/v1/s3-destinations"),
  });
  const destList = destinations.data ?? [];
  const [selectedDest, setSelectedDest] = useState("");
  const activeDestId = selectedDest || destList[0]?.id || "";
  const activeDest = destList.find((d) => d.id === activeDestId);

  const [prefix, setPrefix] = useState("");
  const [objectKey, setObjectKey] = useState("");
  const [passphrase, setPassphrase] = useState("");
  const [expectedChecksum, setExpectedChecksum] = useState("");
  const [activeVerificationId, setActiveVerificationId] = useState<string | null>(null);

  useEffect(() => {
    setPrefix("");
    setObjectKey("");
    setActiveVerificationId(null);
  }, [activeDestId]);

  const listing = useQuery({
    queryKey: ["s3-objects", activeDestId, prefix],
    queryFn: () =>
      api<Schemas["BucketListing"]>(
        `/api/v1/s3-destinations/${activeDestId}/objects?prefix=${encodeURIComponent(prefix)}`,
      ),
    enabled: Boolean(activeDestId),
  });

  const history = useQuery({
    queryKey: ["s3-verifications", activeDestId],
    queryFn: () =>
      api<Verification[]>(`/api/v1/s3-destinations/${activeDestId}/verifications?limit=50`),
    enabled: Boolean(activeDestId),
    refetchInterval: (query) =>
      (query.state.data ?? []).some((v) => v.status === "running") ? 2000 : 30000,
  });

  const activeVerification = useQuery({
    queryKey: ["s3-verification", activeDestId, activeVerificationId],
    queryFn: () =>
      api<Verification>(
        `/api/v1/s3-destinations/${activeDestId}/verifications/${activeVerificationId}`,
      ),
    enabled: Boolean(activeDestId && activeVerificationId),
    refetchInterval: (query) =>
      !query.state.data || query.state.data.status === "running" ? 2000 : false,
  });

  const activeStatus = activeVerification.data?.status;
  useEffect(() => {
    if (activeStatus === "succeeded" || activeStatus === "failed") {
      void queryClient.invalidateQueries({ queryKey: ["s3-verifications", activeDestId] });
      void queryClient.invalidateQueries({ queryKey: ["panel-backups"] });
    }
  }, [activeStatus, activeDestId, queryClient]);

  const verify = useMutation({
    mutationFn: (payload: { key: string; passphrase?: string; expected_checksum?: string }) =>
      api<Verification>(`/api/v1/s3-destinations/${activeDestId}/verify-backup`, {
        method: "POST",
        body: JSON.stringify({
          key: payload.key.trim(),
          passphrase: payload.passphrase?.trim() ? payload.passphrase : undefined,
          expected_checksum: payload.expected_checksum?.trim() || undefined,
        }),
      }),
    onSuccess: (created) => {
      toast.success(t("Storage backup verification started"));
      setActiveVerificationId(created.id);
      setPassphrase("");
      void queryClient.invalidateQueries({ queryKey: ["s3-verifications", activeDestId] });
      void queryClient.invalidateQueries({ queryKey: ["panel-backups"] });
    },
    onError: (err) => toast.error(errorMessage(err, t("Could not start verification"))),
  });

  const anyRunning =
    (history.data ?? []).some((v) => v.status === "running") ||
    activeVerification.data?.status === "running";

  if (!destinations.isPending && destList.length === 0) {
    return (
      <Card title={t("Verify backup from storage")}>
        <Empty>
          {t("Add an {link} before verifying backups from storage.", {
            link: (
              <Link className="text-accent hover:underline" to="/storage/s3">
                {t("S3 destination")}
              </Link>
            ),
          })}
        </Empty>
      </Card>
    );
  }

  const parts = prefix ? prefix.split("/") : [];

  return (
    <div className="space-y-6">
      <Card
        title={t("Verify backup from storage")}
        description={t(
          "Select or browse any backup file in an S3 destination to verify its SHA-256 digest, decryption, compression, archive structure, and PostgreSQL dump header without modifying live data.",
        )}
      >
        <div className="space-y-4">
          <div className="grid gap-3 md:grid-cols-2">
            <Field label={t("Storage repository (S3 destination)")}>
              <Select
                value={activeDestId}
                onChange={(e) => setSelectedDest(e.target.value)}
              >
                {destList.map((d) => (
                  <option key={d.id} value={d.id}>
                    {d.name} ({d.bucket})
                  </option>
                ))}
              </Select>
            </Field>
            <Field
              label={t("Object key")}
              hint={t("Click a file in the repository browser below or enter the full object key.")}
            >
              <TextInput
                value={objectKey}
                onChange={(e) => setObjectKey(e.target.value)}
                placeholder="dymini-panel/panel-nightly-20261212T030000Z.tar.zst.enc"
              />
            </Field>
          </div>

          {activeDestId ? (
            <div className="overflow-hidden rounded-alert border border-line">
              <div className="flex flex-wrap items-center justify-between gap-2 border-b border-line bg-paper/60 px-3 py-2 text-xs">
                <div className="flex flex-wrap items-center gap-1">
                  <button
                    type="button"
                    className="font-medium text-pine hover:underline"
                    onClick={() => setPrefix("")}
                  >
                    {activeDest?.bucket ?? t("Bucket")}
                  </button>
                  {parts.map((part, index) => (
                    <span key={index} className="flex items-center gap-1">
                      <span className="text-faint">/</span>
                      <button
                        type="button"
                        className="hover:underline"
                        onClick={() => setPrefix(parts.slice(0, index + 1).join("/"))}
                      >
                        {part}
                      </button>
                    </span>
                  ))}
                </div>
                <Button
                  quiet
                  size="sm"
                  disabled={listing.isFetching}
                  onClick={() => void listing.refetch()}
                >
                  <Icon
                    name="refresh"
                    size={13}
                    className={listing.isFetching ? "animate-spin" : ""}
                  />
                  {t("Refresh")}
                </Button>
              </div>
              {listing.isLoading ? (
                <Skeleton className="m-3 h-20" />
              ) : listing.error ? (
                <p className="p-3 text-sm text-danger">
                  {errorMessage(listing.error, t("Could not read the bucket"))}
                </p>
              ) : listing.data &&
                listing.data.prefixes.length + listing.data.objects.length === 0 ? (
                <Empty>{t("This folder is empty.")}</Empty>
              ) : (
                <ul className="max-h-72 divide-y divide-line overflow-auto text-sm">
                  {listing.data?.prefixes.map((folder) => (
                    <li key={folder}>
                      <button
                        type="button"
                        className="flex w-full items-center gap-2 px-3 py-2 text-left hover:bg-paper"
                        onClick={() => setPrefix(folder)}
                      >
                        <Icon name="folder" size={15} className="text-faint" />
                        <span className="font-mono text-[13px]">{folder.split("/").pop()}/</span>
                      </button>
                    </li>
                  ))}
                  {listing.data?.objects.map((obj) => {
                    const selected = objectKey === obj.key;
                    return (
                      <li
                        key={obj.key}
                        className={`flex flex-wrap items-center gap-3 px-3 py-2 ${selected ? "bg-pine-soft/40" : "hover:bg-paper/60"}`}
                      >
                        <button
                          type="button"
                          className="min-w-0 flex-1 truncate text-left font-mono text-[13px] text-ink hover:text-pine"
                          onClick={() => setObjectKey(obj.key)}
                        >
                          {obj.key.split("/").pop()}
                        </button>
                        <span className="text-xs text-muted tabular-nums">
                          {formatBytes(obj.size_bytes)}
                        </span>
                        <span className="text-xs text-muted">{formatTime(obj.last_modified)}</span>
                        <Button
                          quiet
                          size="sm"
                          onClick={() => setObjectKey(obj.key)}
                        >
                          {selected ? t("Selected") : t("Select")}
                        </Button>
                      </li>
                    );
                  })}
                </ul>
              )}
              {listing.data?.truncated ? (
                <p className="border-t border-line px-3 py-2 text-xs text-muted">
                  {t("Only the newest 1000 objects are shown.")}
                </p>
              ) : null}
            </div>
          ) : null}

          <form
            className="space-y-3"
            onSubmit={(e) => {
              e.preventDefault();
              if (!objectKey.trim()) {
                toast.error(t("Select or enter a backup object key first"));
                return;
              }
              verify.mutate({
                key: objectKey,
                passphrase,
                expected_checksum: expectedChecksum,
              });
            }}
          >
            <div className="grid gap-3 md:grid-cols-2">
              <Field
                label={t("Passphrase (optional)")}
                hint={t(
                  "Leave blank for unencrypted backups or to automatically use the matching job's saved passphrase.",
                )}
              >
                <TextInput
                  type="password"
                  autoComplete="off"
                  value={passphrase}
                  onChange={(e) => setPassphrase(e.target.value)}
                />
              </Field>
              <Field
                label={t("Expected SHA-256 (optional)")}
                hint={t("64-character hex digest to compare against the downloaded object.")}
              >
                <TextInput
                  value={expectedChecksum}
                  onChange={(e) => setExpectedChecksum(e.target.value)}
                  placeholder="64-character SHA-256 hex"
                />
              </Field>
            </div>
            <div className="flex flex-wrap items-center gap-3">
              <Button
                type="submit"
                disabled={verify.isPending || anyRunning || !activeDestId || !objectKey.trim()}
              >
                {anyRunning
                  ? t("Verification running…")
                  : t("Verify backup from storage")}
              </Button>
              <p className="text-xs text-muted">
                {t("Read-only check: downloads into a private temporary directory and deletes it afterward.")}
              </p>
            </div>
          </form>

          {activeVerification.data ? (
            <div className="pt-2">
              <h3 className="mb-2 text-sm font-semibold text-ink">
                {t("Latest check result")}
              </h3>
              <StorageVerificationReport
                verification={activeVerification.data}
                destinationName={activeDest?.name}
              />
            </div>
          ) : null}
        </div>
      </Card>

      <Card
        title={t("Storage verification history")}
        description={t("Recent non-destructive backup checks performed against this storage repository.")}
        actions={
          <Button
            quiet
            size="sm"
            disabled={history.isFetching}
            onClick={() => void history.refetch()}
          >
            {t("Refresh")}
          </Button>
        }
      >
        {history.isPending ? (
          <p className="text-sm text-muted">{t("Loading…")}</p>
        ) : (history.data ?? []).length === 0 ? (
          <Empty>{t("No storage verifications have been run on this destination yet.")}</Empty>
        ) : (
          <div className="space-y-3">
            {(history.data ?? []).map((item) => (
              <StorageVerificationReport
                key={item.id}
                verification={item}
                destinationName={activeDest?.name}
                busy={verify.isPending || anyRunning}
                onReverify={() =>
                  verify.mutate({
                    key: item.object_key,
                    expected_checksum: item.sha256 ?? undefined,
                  })
                }
              />
            ))}
          </div>
        )}
      </Card>
    </div>
  );
}

/** Dialog triggered from the S3 Object Browser to verify one object directly. */
export function VerifyStorageObjectDialog({
  destinationId,
  objectKey,
  onClose,
}: {
  destinationId: string;
  objectKey: string;
  onClose: () => void;
}) {
  const t = useT();
  const queryClient = useQueryClient();
  const [passphrase, setPassphrase] = useState("");
  const [expectedChecksum, setExpectedChecksum] = useState("");
  const [verificationId, setVerificationId] = useState<string | null>(null);

  const result = useQuery({
    queryKey: ["s3-verification", destinationId, verificationId],
    queryFn: () =>
      api<Verification>(
        `/api/v1/s3-destinations/${destinationId}/verifications/${verificationId}`,
      ),
    enabled: Boolean(verificationId),
    refetchInterval: (query) =>
      !query.state.data || query.state.data.status === "running" ? 2000 : false,
  });

  const start = useMutation({
    mutationFn: () =>
      api<Verification>(`/api/v1/s3-destinations/${destinationId}/verify-backup`, {
        method: "POST",
        body: JSON.stringify({
          key: objectKey,
          passphrase: passphrase.trim() ? passphrase : undefined,
          expected_checksum: expectedChecksum.trim() || undefined,
        }),
      }),
    onSuccess: (created) => {
      setVerificationId(created.id);
      setPassphrase("");
      void queryClient.invalidateQueries({ queryKey: ["s3-verifications", destinationId] });
      void queryClient.invalidateQueries({ queryKey: ["panel-backups"] });
    },
    onError: (err) => toast.error(errorMessage(err, t("Could not start verification"))),
  });

  const running = start.isPending || result.data?.status === "running";

  return (
    <Dialog
      open
      wide
      onClose={() => {
        if (!start.isPending) onClose();
      }}
      title={t("Verify backup object")}
      description={t(
        "Download and verify checksum, encryption, compression, archive structure, and PostgreSQL dump integrity without modifying live data.",
      )}
    >
      <div className="space-y-4">
        <p className="break-all rounded-control border border-line bg-paper px-3 py-2 font-mono text-xs text-ink">
          {objectKey}
        </p>
        <form
          className="space-y-3"
          onSubmit={(e) => {
            e.preventDefault();
            start.mutate();
          }}
        >
          <Field
            label={t("Passphrase (optional)")}
            hint={t(
              "Leave blank for unencrypted backups or to automatically use the matching job's saved passphrase.",
            )}
          >
            <TextInput
              type="password"
              autoComplete="off"
              value={passphrase}
              onChange={(e) => setPassphrase(e.target.value)}
            />
          </Field>
          <Field
            label={t("Expected SHA-256 (optional)")}
            hint={t("64-character hex digest to compare against the downloaded object.")}
          >
            <TextInput
              value={expectedChecksum}
              onChange={(e) => setExpectedChecksum(e.target.value)}
              placeholder="64-character SHA-256 hex"
            />
          </Field>
          <div className="flex justify-end gap-2">
            <Button quiet type="button" onClick={onClose}>
              {t("Close")}
            </Button>
            <Button type="submit" disabled={running}>
              {running ? t("Verification running…") : t("Verify backup")}
            </Button>
          </div>
        </form>
        {result.data ? <StorageVerificationReport verification={result.data} /> : null}
      </div>
    </Dialog>
  );
}
