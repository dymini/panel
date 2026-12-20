import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { toast } from "sonner";
import { api } from "../api";
import { Button, Field, Select, TextArea, TextInput } from "../components/ui";
import { errorMessage } from "../format";
import { useT } from "../i18n";

type Host = { id: string; host: string; mode: string; routing_mode: string; ssl_mode: string; certificate_id: string | null };
type Page = { id: string; host_id: string; mode: string; slug: string; name: string; html: string };
type PageSummary = Omit<Page, "html">;
type Certificate = { id: string; name: string };
type HostForm = Omit<Host, "id"> & { overwrite_dns: boolean };
type PageForm = Pick<Page, "host_id" | "slug" | "name" | "html">;
const blankHost = (): HostForm => ({ host: "", mode: "dedicated", routing_mode: "direct", ssl_mode: "letsencrypt", certificate_id: null, overwrite_dns: false });
const blankPage = (): PageForm => ({ host_id: "", slug: "", name: "", html: "" });

export function StaticPagesPage() {
  const t = useT();
  const client = useQueryClient();
  const [hostEdit, setHostEdit] = useState<string | null>(null);
  const [pageEdit, setPageEdit] = useState<string | null>(null);
  const [host, setHost] = useState<HostForm>(blankHost);
  const [page, setPage] = useState<PageForm>(blankPage);
  const hosts = useQuery({ queryKey: ["static-hosts"], queryFn: () => api<Host[]>("/api/v1/static-page-hosts") });
  const pages = useQuery({ queryKey: ["static-pages"], queryFn: () => api<PageSummary[]>("/api/v1/static-pages") });
  const certificates = useQuery({ queryKey: ["certificates"], queryFn: () => api<Certificate[]>("/api/v1/certificates") });
  const refresh = async () => { await Promise.all([client.invalidateQueries({ queryKey: ["static-hosts"] }), client.invalidateQueries({ queryKey: ["static-pages"] }), client.invalidateQueries({ queryKey: ["global-domains"] })]); };
  const saveHost = useMutation({
    mutationFn: () => api(`/api/v1/static-page-hosts${hostEdit ? `/${hostEdit}` : ""}`, { method: hostEdit ? "PUT" : "POST", body: JSON.stringify(host) }),
    onSuccess: async () => { setHost(blankHost()); setHostEdit(null); await refresh(); toast.success(t("Static hostname saved")); },
    onError: (error) => toast.error(errorMessage(error, t("Could not save static hostname"))),
  });
  const savePage = useMutation({
    mutationFn: () => api(`/api/v1/static-pages${pageEdit ? `/${pageEdit}` : ""}`, { method: pageEdit ? "PUT" : "POST", body: JSON.stringify(page) }),
    onSuccess: async () => { setPage(blankPage()); setPageEdit(null); await refresh(); toast.success(t("Static page saved")); },
    onError: (error) => toast.error(errorMessage(error, t("Could not save static page"))),
  });
  const remove = useMutation({
    mutationFn: ({ kind, id }: { kind: "static-page-hosts" | "static-pages"; id: string }) => api(`/api/v1/${kind}/${id}`, { method: "DELETE" }),
    onSuccess: refresh,
    onError: (error) => toast.error(errorMessage(error, t("Could not delete item"))),
  });
  const selectedHost = hosts.data?.find((item) => item.id === page.host_id);
  return <div className="space-y-6">
    <div><h1 className="text-2xl font-semibold">{t("Static pages")}</h1><p className="text-sm text-muted">{t("Publish HTML on dedicated hostnames or on one shared hostname with a slug per page.")}</p></div>
    {(hosts.error || pages.error) ? <p role="alert" className="text-danger">{t("Could not load static pages")}</p> : null}
    <section className="space-y-3 rounded border border-line p-4">
      <h2 className="text-lg font-semibold">{t("Static hostnames")}</h2>
      <p className="text-sm text-muted">{t("A hostname is reserved for static pages and cannot also route a service or the panel.")}</p>
      {(hosts.data ?? []).map((item) => <div key={item.id} className="flex flex-wrap items-center gap-2 border-t border-line py-2 text-sm">
        <span className="min-w-0 flex-1 break-all"><strong>{item.host}</strong> · {t(item.mode === "shared" ? "Shared slugs" : "Dedicated page")} · {item.routing_mode}</span>
        <Button quiet size="sm" onClick={() => { setHostEdit(item.id); setHost({ ...item, overwrite_dns: false }); }}>{t("Edit")}</Button>
        <Button variant="danger" size="sm" onClick={() => { if (window.confirm(t("Delete this hostname and all its pages?"))) remove.mutate({ kind: "static-page-hosts", id: item.id }); }}>{t("Delete")}</Button>
      </div>)}
      <form className="grid gap-3 md:grid-cols-2" onSubmit={(event) => { event.preventDefault(); saveHost.mutate(); }}>
        <Field label={t("Hostname")}><TextInput required value={host.host} onChange={(e) => setHost({ ...host, host: e.target.value })} placeholder="pages.example.com" /></Field>
        <Field label={t("Hosting mode")}><Select disabled={Boolean(hostEdit)} value={host.mode} onChange={(e) => setHost({ ...host, mode: e.target.value })}><option value="dedicated">{t("Dedicated page")}</option><option value="shared">{t("Shared slugs")}</option></Select></Field>
        <Field label={t("Routing mode")}><Select value={host.routing_mode} onChange={(e) => setHost({ ...host, routing_mode: e.target.value })}><option value="direct">{t("Direct")}</option><option value="cloudflare">Cloudflare</option></Select></Field>
        <Field label={t("TLS mode")}><Select value={host.ssl_mode} onChange={(e) => setHost({ ...host, ssl_mode: e.target.value, certificate_id: null })}><option value="letsencrypt">Let's Encrypt</option><option value="custom">{t("Custom certificate")}</option><option value="none">{t("No TLS")}</option></Select></Field>
        {host.ssl_mode === "custom" ? <Field label={t("Certificate")}><Select required value={host.certificate_id ?? ""} onChange={(e) => setHost({ ...host, certificate_id: e.target.value || null })}><option value="">{t("Select a certificate")}</option>{certificates.data?.map((cert) => <option key={cert.id} value={cert.id}>{cert.name}</option>)}</Select></Field> : null}
        {host.routing_mode === "cloudflare" ? <label className="flex items-center gap-2 text-sm"><input type="checkbox" checked={host.overwrite_dns} onChange={(e) => setHost({ ...host, overwrite_dns: e.target.checked })} />{t("Replace existing unmanaged DNS records")}</label> : null}
        <div className="flex gap-2 md:col-span-2"><Button type="submit" disabled={saveHost.isPending}>{hostEdit ? t("Save hostname") : t("Add hostname")}</Button>{hostEdit ? <Button quiet type="button" onClick={() => { setHostEdit(null); setHost(blankHost()); }}>{t("Cancel")}</Button> : null}</div>
      </form>
    </section>
    <section className="space-y-3 rounded border border-line p-4">
      <h2 className="text-lg font-semibold">{t("Pages")}</h2>
      {(pages.data ?? []).map((item) => { const pageHost = hosts.data?.find((h) => h.id === item.host_id); return <div key={item.id} className="flex flex-wrap items-center gap-2 border-t border-line py-2 text-sm">
        <span className="min-w-0 flex-1 break-all"><strong>{item.name}</strong> · {pageHost?.host}{item.mode === "shared" ? `/${item.slug}` : "/"}</span>
        <Button quiet size="sm" onClick={() => { void api<Page>(`/api/v1/static-pages/${item.id}`).then((full) => { setPageEdit(full.id); setPage({ host_id: full.host_id, name: full.name, slug: full.slug, html: full.html }); }).catch((error: unknown) => toast.error(errorMessage(error, t("Could not load static pages")))); }}>{t("Edit")}</Button>
        <Button variant="danger" size="sm" onClick={() => { if (window.confirm(t("Delete this static page?"))) remove.mutate({ kind: "static-pages", id: item.id }); }}>{t("Delete")}</Button>
      </div>; })}
      <form className="grid gap-3 md:grid-cols-2" onSubmit={(event) => { event.preventDefault(); savePage.mutate(); }}>
        <Field label={t("Page name")}><TextInput required maxLength={200} value={page.name} onChange={(e) => setPage({ ...page, name: e.target.value })} /></Field>
        <Field label={t("Hostname")}><Select required value={page.host_id} onChange={(e) => setPage({ ...page, host_id: e.target.value, slug: "" })}><option value="">{t("Select a hostname")}</option>{hosts.data?.map((item) => <option key={item.id} value={item.id}>{item.host}</option>)}</Select></Field>
        {selectedHost?.mode === "shared" ? <Field label={t("Slug")} hint={t("Use lowercase letters, numbers and single hyphens.")}><TextInput required maxLength={100} pattern="[a-z0-9]+(-[a-z0-9]+)*" value={page.slug} onChange={(e) => setPage({ ...page, slug: e.target.value })} /></Field> : null}
        <Field label={t("Upload index.html")} hint={t("Maximum HTML size: 2 MiB.")}><input type="file" accept=".html,text/html" onChange={(e) => { const file = e.target.files?.[0]; if (!file) return; if (file.size > 2_097_152) { toast.error(t("Maximum HTML size: 2 MiB.")); return; } void file.text().then((html) => setPage((current) => ({ ...current, html }))); }} /></Field>
        <div className="md:col-span-2"><Field label="HTML"><TextArea required rows={14} value={page.html} onChange={(e) => setPage({ ...page, html: e.target.value })} /></Field></div>
        <div className="flex gap-2 md:col-span-2"><Button type="submit" disabled={savePage.isPending}>{pageEdit ? t("Save page") : t("Add page")}</Button>{pageEdit ? <Button quiet type="button" onClick={() => { setPageEdit(null); setPage(blankPage()); }}>{t("Cancel")}</Button> : null}</div>
      </form>
    </section>
  </div>;
}
