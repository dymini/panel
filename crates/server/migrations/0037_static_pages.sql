-- Static hosts are local to the panel server. A shared host owns one URL
-- namespace, while a dedicated host serves one page at its root.
CREATE TABLE static_page_hosts (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    host TEXT NOT NULL CHECK (host = lower(host)),
    mode TEXT NOT NULL CHECK (mode IN ('dedicated', 'shared')),
    routing_mode TEXT NOT NULL DEFAULT 'direct' CHECK (routing_mode IN ('direct', 'cloudflare')),
    ssl_mode TEXT NOT NULL DEFAULT 'letsencrypt' CHECK (ssl_mode IN ('letsencrypt', 'custom', 'none')),
    certificate_id UUID REFERENCES certificates(id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (host),
    UNIQUE (id, mode)
);

CREATE UNIQUE INDEX static_page_single_shared_host ON static_page_hosts ((mode)) WHERE mode = 'shared';

CREATE TABLE static_pages (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    host_id UUID NOT NULL,
    mode TEXT NOT NULL,
    slug TEXT NOT NULL DEFAULT '',
    name TEXT NOT NULL CHECK (length(trim(name)) BETWEEN 1 AND 200),
    html TEXT NOT NULL CHECK (octet_length(html) <= 2097152),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY (host_id, mode) REFERENCES static_page_hosts(id, mode) ON DELETE CASCADE,
    CHECK ((mode = 'dedicated' AND slug = '') OR
           (mode = 'shared' AND slug ~ '^[a-z0-9]+(-[a-z0-9]+)*$' AND length(slug) <= 100)),
    UNIQUE (host_id, slug)
);

-- Reserve a hostname across all ingress producers, including templates and
-- preview jobs. Serialize competing changes for the same name.
CREATE FUNCTION guard_static_hostname() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE candidate TEXT;
BEGIN
    IF TG_TABLE_NAME = 'panel_settings' THEN
        candidate := NEW.panel_domain;
    ELSIF TG_TABLE_NAME = 'access_settings' THEN
        candidate := NEW.portal_host;
    ELSE
        candidate := NEW.host;
    END IF;
    IF candidate IS NULL OR candidate = '' THEN RETURN NEW; END IF;
    candidate := lower(candidate);
    PERFORM pg_advisory_xact_lock(hashtextextended('dymini-static-host:' || candidate, 0));
    IF TG_TABLE_NAME = 'static_page_hosts' THEN
        IF EXISTS (SELECT 1 FROM domains WHERE lower(host) = candidate)
           OR EXISTS (SELECT 1 FROM panel_settings WHERE lower(panel_domain) = candidate)
           OR EXISTS (SELECT 1 FROM access_settings WHERE lower(portal_host) = candidate) THEN
            RAISE EXCEPTION 'hostname is already routed' USING ERRCODE = '23505';
        END IF;
    ELSIF EXISTS (SELECT 1 FROM static_page_hosts WHERE host = candidate) THEN
        RAISE EXCEPTION 'hostname belongs to static pages' USING ERRCODE = '23505';
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER static_host_reservation BEFORE INSERT OR UPDATE OF host ON static_page_hosts
    FOR EACH ROW EXECUTE FUNCTION guard_static_hostname();
CREATE TRIGGER static_domain_reservation BEFORE INSERT OR UPDATE OF host ON domains
    FOR EACH ROW EXECUTE FUNCTION guard_static_hostname();
CREATE TRIGGER static_panel_reservation BEFORE INSERT OR UPDATE OF panel_domain ON panel_settings
    FOR EACH ROW EXECUTE FUNCTION guard_static_hostname();
CREATE TRIGGER static_access_reservation BEFORE INSERT OR UPDATE OF portal_host ON access_settings
    FOR EACH ROW EXECUTE FUNCTION guard_static_hostname();
