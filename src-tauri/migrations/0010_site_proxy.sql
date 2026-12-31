-- 0010_site_proxy: a site can pass requests to an app on this computer instead of serving
-- files: the app's port on 127.0.0.1 / [::1] (ADR 0027).
ALTER TABLE sites ADD COLUMN proxy_port INTEGER NULL CHECK (proxy_port BETWEEN 1 AND 65535);
