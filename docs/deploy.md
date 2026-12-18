# Deploying to a single VPS

One Linode (shared CPU, 4 GB, us-ord, Debian 12) runs the whole stack with `docker compose`: Postgres,
the three services, the static web UI container, the Caddy gateway (automatic HTTPS) and a nightly backup job. Object storage is Linode
Object Storage (us-ord-10), and images come from GHCR (private by default). Nothing is built on the server.

```
internet -> :80/:443 Caddy (TLS) -> auth :3001 / assets :3002 / web :8080 (everything else)       worker (no port)
                                        \-> Postgres (not published)   backup -> bucket backups/postgres/
clients  <-> presigned URLs <-> Linode Object Storage (bytes never touch the API)
```

Files: `docker-compose.yml` (base, local) + `docker-compose.prod.yml` (override), `.env.prod` (from
`.env.prod.example`, on the server only), `infra/caddy/Caddyfile.prod` (+ `infra/caddy/tls/<mode>/`,
`infra/caddy/cloudflare-ips.caddy`), `infra/backup/`. Behind the Cloudflare proxy, see "Cloudflare" below.

You create the server, Cloud Firewall and DNS yourself; this runbook says what to create.

## Security settings (auth service)

| Variable | Default | Meaning |
|---|---|---|
| `REGISTRATION_MODE` | `invite` | `invite`: the first account registers freely (and becomes the admin); every later one needs a single-use invite link made by an admin ([`admin.md`](admin.md)), otherwise 403. `open`: anyone may register. `first_user`: sign-up works only while the `users` table is empty, so the owner claims the instance and registration then closes (403). `closed`: `POST /auth/register` always returns 403. Every value an older deployment may set keeps its meaning. |
| `COOKIE_SECURE` | `true` | `Secure` attribute on the session cookie. Local compose sets it to `false` (plain http); the prod override pins `true`. |
| `AUTH_TOTP_KEY` | unset | Server key that seals two-factor (TOTP) secrets and keys the hash of recovery codes: 32 random bytes as base64 or 64 hex characters. **Unset: two-factor authentication is switched off** (nobody can enrol, the admin page says so, and an account that already has it cannot sign in until the key is back). A malformed value stops the service at startup. See "Upgrading: two-factor authentication" below. |
| `AUTH_RATE_LIMIT_BURST` / `AUTH_RATE_LIMIT_PER_MINUTE` | `10` / `10` | Token bucket per client IP for `POST /auth/login`, `/auth/register` and the command-line login endpoints that take a code (`/auth/cli/token`, `/auth/cli/device`, `/auth/cli/device/lookup`); they share one bucket. Over the limit: `429` with `Retry-After`. Separately, the server holds at most 500 open device-code logins and 5 uncollected approved logins per account (see docs/import.md, "Log in"). |
| `AUTH_RATE_LIMIT_MAX_KEYS` | `10000` | Upper bound on tracked client IPs (memory is bounded; stale entries are evicted first). IPv6 clients are keyed by /64. |
| `TRUSTED_PROXIES` | loopback + private ranges | Peers allowed to supply `X-Forwarded-For`. `none` disables forwarded headers. |

Invalid values stop the service at startup instead of falling back to something looser.

`TRASH_RETENTION_DAYS` (assets service, default `30`, 1 to 36500): how long a photo stays in the trash before it is
deleted permanently. Trash, restore and permanent deletion (including old object versions on this versioned
bucket) are described in [`library.md`](library.md).

Registration is race-safe in every mode: it takes a transaction-scoped Postgres advisory lock, checks whether the
table is empty and inserts, so concurrent sign-ups produce exactly one first account (the admin) and a single-use
invite registers exactly one person (covered by tests that fire 10 to 12 at once). The local compose stack sets
`REGISTRATION_MODE=open` by default so `just e2e` can register a throwaway user on every run; production defaults to
`invite`.

**Upgrading: two-factor authentication and API key scopes (migration 0021).** One migration, no job queued, nothing rewritten:
it adds three empty tables (2FA secrets, recovery codes, sign-in challenges), a flag on sessions, and `scope` and `expires_at` on
`api_keys` (every existing key becomes `full` with no expiry, so no CLI or script stops working). To let people turn on two-factor
authentication, generate a key once and give it to the auth service:

```sh
# on your machine or the server; prints 44 characters, no newline issues
openssl rand -base64 32
# add to ~/cyanotype/.env.prod (the deploy never overwrites it):
#   AUTH_TOTP_KEY=<the value printed above>
dc up -d auth        # recreate the auth service so it reads the new value
```

Back the key up with your other secrets, apart from the database dump. Changing or losing it makes every enrolled secret unreadable:
those accounts then see "ask the administrator", and an administrator resets them (Admin > Security; audit-logged) and they enrol
again. Deploying without the key is safe: the feature is simply off, and the admin Security page shows a warning.

**Upgrading an existing instance (administration, migrations 0016 and 0017).** Migration 0016 makes the earliest-created account
an admin, so a single-owner instance upgrades with its owner as admin and nobody locked out (one row is updated, no
job is queued). If your `.env.prod` sets `REGISTRATION_MODE=first_user` or `closed` explicitly it keeps working as
before; to let the admin invite people, change it to `invite` and recreate the auth service (`dc up -d auth`). Without
a setting the default is now `invite`, which differs from the old default only in that an admin can open the door with
invite links. Migration 0017 adds the usage counters: one grouped pass over `assets` fills them (seconds at 50,000 photos), triggers
keep them current, and no job is queued. The worker then measures the sizes of the existing thumbnails a couple of thousand a
night (`USAGE_MEASURE_PER_RUN`, default 2000, optional). Migration 0018 adds three nullable limit columns to `users` (no rewrite, nothing set): every existing account stays unlimited until an admin sets a limit; no env change, no job queued. Migration 0019 adds `users.disabled_at` and two empty tables (password reset links) and an index: nothing rewritten, no job queued; the worker starts publishing its memory and version once a minute and handles account-deletion tasks, so deploy the worker with the services. The admin health card reads the backup from `backups/postgres/` in the bucket (set `BACKUP_PREFIX` on the assets service too if the backup service uses another) and the version from `DD_VERSION` (the image tag). If the admin account is ever lost, promote one by SQL:
`UPDATE users SET role = 'admin' WHERE lower(email) = lower('you@example.com');`.

**Client-IP trust model.** The rate limiter keys on the socket peer. If, and only if, the peer is inside
`TRUSTED_PROXIES` (the Caddy container on the private compose network, which is the only thing that can
reach auth), the right-most `X-Forwarded-For` entry that is not itself a trusted proxy is used instead.
Caddy replaces any client-supplied `X-Forwarded-For` with the real peer address, and the auth port is not
published, so clients cannot choose their own address. A direct connection from anywhere else ignores the
header entirely. Limits are per process: with several auth replicas each keeps its own bucket.

Behind Cloudflare, Caddy resolves the real client from `CF-Connecting-IP` (only when the TCP peer is a
Cloudflare edge range) and sends the auth service exactly that address as the single `X-Forwarded-For`
value, so the limiter keys on the real user (see "Cloudflare"). Without Cloudflare (`CADDY_TLS_MODE=auto`),
Caddy uses the TCP peer.

Caveat (direct mode only, no Cloudflare): Docker publishes IPv6 ports through a userland proxy, which hides
the real client address (every IPv6 visitor then looks like the bridge gateway and shares one bucket).
Unless you have enabled `"ip6tables": true` in `/etc/docker/daemon.json`, create only an A record, not an
AAAA. Behind Cloudflare this does not matter: clients reach Cloudflare over IPv4 or IPv6, Cloudflare
connects to the origin over IPv4, and the client address arrives in `CF-Connecting-IP`.

## 1. Create the Linode

Cloud Manager -> Create Linode: Image Debian 12, Region Chicago, IL (us-ord), Shared CPU 4 GB, a root
password you will not use (SSH keys only, below), add your SSH public key, and enable backups if you want
VM-level snapshots on top of the Postgres dumps. Note the IPv4 address.

### Object storage settings (Linode, us-ord-10)

Use `S3_ENDPOINT=https://us-ord-10.linodeobjects.com`, `S3_REGION=us-ord-10` and `S3_FORCE_PATH_STYLE=true`.
The region is the cluster ID (`us-ord-10`), not `us-east-1`. These values were verified against us-ord-10
(head-bucket, versioning status and listing all work with them). The backup job uses the same variables.
To move the library to another store later (for example Cloudflare R2), see [`bucket-move.md`](bucket-move.md).

## 2. Cloud Firewall

Cloud Manager -> Firewalls -> Create, attach it to the Linode. Inbound policy Drop, rules:

| Protocol | Ports | Sources |
|---|---|---|
| TCP | 80 | all IPv4 / IPv6 (Let's Encrypt HTTP challenge and the redirect to https) |
| TCP | 443 | all IPv4 / IPv6 |

With the Cloudflare proxy, restrict 80/443 to Cloudflare's ranges instead (see "Cloudflare", step 4).
| TCP | 22 | your own IP (`/32`) only |

Outbound: accept. Postgres (5432) and the service ports are neither published by compose nor allowed by
the firewall. Docker bypasses host firewalls like ufw by writing its own iptables rules, so rely on the Cloud
Firewall.

### Bootstrap script

`scripts/bootstrap-server.sh` does steps 3 to 5 below in one go (and the Docker install and the `.env.prod`
skeleton). Run it once, as root, on the fresh server. It is idempotent, needs no git or GitHub access, and never
overwrites an existing `.env.prod`. Generate the deploy keypair on your own machine, never on the server:

```sh
ssh-keygen -t ed25519 -f ~/.ssh/cyanotype-deploy -C cyanotype-deploy -N ''
scp scripts/bootstrap-server.sh root@<ip>:
ssh root@<ip> 'DEPLOY_PUBKEY="$(cat)" bash bootstrap-server.sh' < ~/.ssh/cyanotype-deploy.pub
```

(Or paste it: `ssh root@<ip>`, `cat > bootstrap-server.sh`, paste, Ctrl-D, then
`DEPLOY_PUBKEY='ssh-ed25519 AAAA... cyanotype-deploy' bash bootstrap-server.sh`.) Optional variables: `DEPLOY_USER`
(`deploy`), `HOSTNAME_FQDN` (`photos-dev.cyanotype.app`), `HARDEN_SSH` (`1`), `PUBLIC_IP`. SSH hardening (keys only,
`PermitRootLogin prohibit-password`) is applied only if both root and the deploy user already have an
authorized key, so add your own key to `/root/.ssh/authorized_keys` first (Linode does this when you pick an SSH
key at creation). It ends by printing `DEPLOY_HOST`, `DEPLOY_USER`, the exact `DEPLOY_KNOWN_HOSTS` line (read from
the server's own host key) with its fingerprint, and the remaining steps. It does not configure a host firewall;
use the Linode Cloud Firewall.

## 3. Harden the host

As root, once:

```sh
adduser --disabled-password --gecos "" deploy
install -d -m 700 -o deploy -g deploy /home/deploy/.ssh
cp /root/.ssh/authorized_keys /home/deploy/.ssh/ && chown deploy:deploy /home/deploy/.ssh/authorized_keys
usermod -aG sudo deploy      # optional; set a password or use passwordless sudo deliberately

# SSH keys only, no root login
cat >/etc/ssh/sshd_config.d/10-hardening.conf <<'CONF'
PermitRootLogin no
PasswordAuthentication no
KbdInteractiveAuthentication no
CONF
systemctl reload ssh      # keep this session open and test a second login as deploy first

apt-get update && apt-get -y install unattended-upgrades
dpkg-reconfigure -plow unattended-upgrades    # answer Yes
```

## 4. Install Docker

As `deploy` (with sudo), from Docker's official apt repository:

```sh
sudo apt-get install -y ca-certificates curl
sudo install -m 0755 -d /etc/apt/keyrings
sudo curl -fsSL https://download.docker.com/linux/debian/gpg -o /etc/apt/keyrings/docker.asc
echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/debian $(. /etc/os-release && echo $VERSION_CODENAME) stable" | sudo tee /etc/apt/sources.list.d/docker.list
sudo apt-get update
sudo apt-get install -y docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin
sudo usermod -aG docker deploy      # log out and in again
docker compose version              # must be >= 2.24 (the prod file uses !reset / !override)
```

Members of the `docker` group are effectively root on the host; that is why the deploy user is dedicated.
Docker's default json-file logging has no size cap; add `{"log-driver":"json-file","log-opts":{"max-size":"20m","max-file":"5"}}`
to `/etc/docker/daemon.json` and `sudo systemctl restart docker` before the first deploy.

## 5. Prepare the deploy directory (no git on the server)

The repository is private and the server never runs git or holds any GitHub credential. It only needs the
runtime files (compose files and `infra/caddy`), which every deploy ships to it as a small "deploy bundle"
(`scripts/make-deploy-bundle.sh`; no source, no `.env*`, no `certs/`). GitHub deploy keys are not needed (and
are disabled for the organization). So the manual part is just the directory and the secrets:

```sh
mkdir -p ~/cyanotype/certs && chmod 700 ~/cyanotype/certs
cd ~/cyanotype
$EDITOR .env.prod        # start from .env.prod.example in the repo; fill every value; chmod 600 .env.prod
chmod 600 .env.prod
```

Put `.env.prod` (mode 600) and, for Cloudflare, `certs/` (see "Cloudflare") there. The first deploy
(Actions -> Deploy -> Run workflow, or `just deploy`) ships `docker-compose.yml`, `docker-compose.prod.yml`
and `infra/caddy/**` into the directory. Deploys replace only those managed files; `.env.prod`, `certs/` and
all data are never touched (only the `CYANOTYPE_VERSION` line of `.env.prod` is updated).

(If you copy the env file from your machine: `scp -p .env.prod deploy@HOST:cyanotype/ && ssh deploy@HOST chmod 600 cyanotype/.env.prod`.)
Generate the database password with `openssl rand -base64 24 | tr -d '/+='`. The bucket must exist, with
an access key limited to it (Linode: Object Storage -> Access Keys -> Limited Access, read/write on that bucket).

## 6. Pull access to GHCR (images are private)

The published images stay private, so the server must authenticate to pull them. There are two ways:

- **Automated deploys (recommended)**: the GitHub Actions deploy workflow logs the server in with its own
  short-lived `GITHUB_TOKEN` for the duration of a deploy and logs out afterwards. No long-lived token is
  stored on the server. See "Setting up automated deploys".
- **Manual deploys** (`just deploy` or running compose by hand): either export `GHCR_TOKEN` (and `GHCR_USER`) on
  your machine so `just deploy` pipes it over stdin for that deploy only (login, then logout), or log in once on the
  server. For the latter create a fine-grained or classic personal
  access token with only `read:packages`, then on the server `echo "$PAT" | docker login ghcr.io -u <github-user> --password-stdin`
  (typed into the session, not saved in a file). The credential is stored in `~/.docker/config.json` (mode 600);
  revoke the PAT when you retire the server.

To make the images public instead, change the package visibility in GitHub (Packages -> Package settings) and
skip authentication; the default is private.

## 7. DNS

Create an `A` record for the instance hostname pointing at the Linode's IPv4 address (TTL 300 while
testing). Keep the apex `cyanotype.app` for the project website and give each instance a one-level subdomain
(e.g. `photos-dev`, not `photos.dev`; see the Cloudflare note below); this
dev-tier instance is `photos-dev.cyanotype.app`, set as `CYANOTYPE_HOSTNAME` in `.env.prod`. Skip the AAAA
record unless IPv6 is handled as described under the client-IP caveat. In the default `auto` mode, Caddy
requests the certificate on the first start once the name resolves to the server and ports 80/443 are open.
If the record is proxied by Cloudflare, follow "Cloudflare" instead.

## Cloudflare (proxied DNS)

`photos-dev.cyanotype.app` is proxied by Cloudflare (orange cloud). Caddy then runs with
`CADDY_TLS_MODE=cloudflare-origin`: it serves a Cloudflare Origin CA certificate, does no ACME (Let's Encrypt
cannot validate through the proxy), and takes the real client IP from `CF-Connecting-IP`. The other mode,
`auto` (default), is for DNS-only records and gets a Let's Encrypt certificate. Cloudflare terminates the
browser's TLS, then opens a second TLS connection to the origin and checks the Origin CA certificate there.

**Hostname depth.** With the proxy on, the hostname must be ONE level under the zone (e.g.
`photos-dev.cyanotype.app`), because Cloudflare's free Universal SSL edge certificate covers only
`cyanotype.app` and `*.cyanotype.app`, not deeper names such as `photos.dev.cyanotype.app` (those fail the TLS
handshake at the edge). The alternatives are Cloudflare Advanced Certificate Manager (paid) or a grey-cloud
(DNS-only) record with `CADDY_TLS_MODE=auto`. The Origin CA certificate must also cover the hostname; the
default `*.cyanotype.app` does.

```
client -> Cloudflare edge --(TLS, Origin CA cert, SNI photos-dev.cyanotype.app)--> Caddy :443 -> auth/assets
```

### 1. DNS

Dashboard -> DNS -> Records: one `A` record, name `photos-dev` (zone `cyanotype.app`), IPv4 `<your Linode public IPv4>`,
Proxy status **Proxied** (orange cloud). No AAAA record is needed: Cloudflare answers IPv6 clients itself
and reaches the origin over IPv4.

### 2. Origin CA certificate

Dashboard -> SSL/TLS -> Origin Server -> Create Certificate. Choose "Generate private key and CSR with
Cloudflare" with key type RSA (2048) or ECDSA, hostnames `photos-dev.cyanotype.app` (add more only if you
need them; the default wildcard `*.cyanotype.app` also covers it), validity 15 years. Copy the certificate (PEM) and
the private key (shown once). On the server:

```sh
cd ~/cyanotype
mkdir -p certs && chmod 700 certs
$EDITOR certs/origin.pem        # paste the certificate
$EDITOR certs/origin-key.pem    # paste the private key
chmod 600 certs/origin.pem certs/origin-key.pem
```

`certs/` is gitignored and mounted read-only into the gateway at `/etc/cyanotype-certs/`. The key must
never be committed or pasted anywhere else. Caddy runs as root in its container, so mode 600 owned by
`deploy` is enough for it to read the files.

### 3. SSL/TLS mode: Full (strict)

Dashboard -> SSL/TLS -> Overview -> Full (strict). Do not use Flexible (plain http to the origin) or Full
(non-strict). Optionally enable "Always Use HTTPS" and a minimum TLS version of 1.2 (SSL/TLS -> Edge Certificates).

### 4. Restrict the origin to Cloudflare (Linode Cloud Firewall)

Origin CA certificates are trusted only by Cloudflare, and anyone who reaches the origin directly could
forge `CF-Connecting-IP`-less traffic or bypass Cloudflare's protections. In the Linode UI (Firewalls ->
your firewall -> Inbound rules) replace the "all IPv4 / IPv6" rules for 80 and 443 with:

| Protocol | Ports | Sources |
|---|---|---|
| TCP | 80, 443 | Cloudflare IPv4 ranges from https://www.cloudflare.com/ips-v4 and IPv6 ranges from https://www.cloudflare.com/ips-v6 |
| TCP | 22 | your own IP (`/32`) only (unchanged) |

Policy stays Drop. Linode firewall rules take a limited number of addresses per rule, so split the ranges
over several rules (for example one for 80,443 with the v4 list, one for v6). Even with a correct firewall,
Caddy only believes `CF-Connecting-IP` from those same ranges, so a direct request cannot spoof it.
Cloudflare publishes changes rarely; re-check the lists now and then (below).

### 5. Server: switch the gateway to the mode

In `.env.prod` set `CADDY_TLS_MODE=cloudflare-origin` (and keep `CYANOTYPE_HOSTNAME=photos-dev.cyanotype.app`), then:

```sh
dc up -d gateway        # recreates only the gateway
dc logs gateway | tail  # no "obtaining certificate" lines: ACME is off
curl -fsS https://photos-dev.cyanotype.app/healthz      # through Cloudflare
```

### Real client IP

`infra/caddy/tls/cloudflare-origin/servers.caddy` sets, in Caddy's global `servers` options,
`trusted_proxies static <Cloudflare ranges>` (from `infra/caddy/cloudflare-ips.caddy`),
`client_ip_headers CF-Connecting-IP X-Forwarded-For` and `trusted_proxies_strict`. Caddy therefore uses
`CF-Connecting-IP` only when the TCP peer is a Cloudflare edge; from any other peer, headers are ignored and
the peer address is the client. The access log's `request.client_ip` is that resolved address
(`request.remote_ip` is the edge or peer). The gateway then sets the upstream `X-Forwarded-For` to the
single value `{client_ip}`, discarding Cloudflare's own XFF chain (which would otherwise end in an edge
address). The auth service trusts `X-Forwarded-For` only from the gateway (`TRUSTED_PROXIES`, default private
ranges, which covers the compose network), so the rate limiter keys on the real user. Chain:
client -> Cloudflare (adds `CF-Connecting-IP`) -> Caddy (trusted peer, resolves `client_ip`) -> auth
(trusted peer, reads the single XFF entry). Verified locally with a stand-in upstream; after going live,
check that `request.client_ip` in `dc logs gateway` is your own public IP, not a `104.x`/`172.x` address.

**Refreshing the ranges.** Run `scripts/update-cloudflare-ips.sh` (fetches ips-v4 and ips-v6 and rewrites
`infra/caddy/cloudflare-ips.caddy`), review the diff, commit, merge and deploy (the server has no git, so a change made only on the server is
overwritten by the next deploy). Update the Linode firewall rules to match.

### Large uploads and caching

- **Uploads and downloads bypass Cloudflare.** Photo bytes move through presigned URLs straight to and from
  Linode Object Storage, so Cloudflare's request-body limit (100 MB on Free/Pro) does not apply. Only small
  JSON API calls (`/auth/*`, `/assets/*`) go through Cloudflare, plus `/healthz`.
- **API responses are not cached.** The gateway sets `Cache-Control: no-store` on every `/auth/*` and
  `/assets/*` response, replacing whatever the service sent (the services send none). Cloudflare does not
  cache JSON by default anyway; this keeps it that way even if someone adds a "cache everything" rule. Do not
  add Cache Rules for this hostname.
- The Deploy workflow's health check (`https://<hostname>/healthz`) works through Cloudflare unchanged.

## 8. First deploy

Run Actions -> Deploy -> Run workflow (see "Setting up automated deploys"), or `DEPLOY_HOST=deploy@<origin-ip> just deploy`.
That ships the compose and Caddy files, then pulls, migrates and starts the stack. To drive it by hand on the server
afterwards (the files are there once a deploy has run):

```sh
cd ~/cyanotype
alias dc='docker compose --env-file .env.prod -f docker-compose.yml -f docker-compose.prod.yml'
dc pull                    # images from GHCR
dc run --rm migrate        # starts Postgres, applies migrations
dc up -d --wait
dc ps
curl -fsS https://photos-dev.cyanotype.app/healthz
```

Register the owner account right away (with `first_user` or `invite` the first caller claims the instance and becomes its admin):

```sh
curl -fsS -c /dev/null -H 'content-type: application/json' \
  -d '{"email":"you@example.com","password":"a long passphrase"}' https://photos-dev.cyanotype.app/auth/register
```

A second registration without an invite now returns 403. Then run the smoke test from your machine against the instance:
`E2E_EMAIL=... E2E_PASSWORD=... BASE_URL=https://photos-dev.cyanotype.app just e2e` (note: browser-style
direct uploads are subject to the CORS caveat below; the script uploads with curl, which is fine).

## 9. Updating

Image versions are tags published by CI: `sha-<short>` on every push to main, `latest` for main, and
`X.Y.Z` for `vX.Y.Z` tags. `CYANOTYPE_VERSION` in `.env.prod` selects one.

- **Automatic/CI**: see "Setting up automated deploys".
- **Manual from your machine**: `DEPLOY_HOST=deploy@<origin-ip> just deploy [version]` (default `latest`). It builds
  the deploy bundle for that version locally (`sha-<short>` -> that commit, `X.Y.Z` -> tag `vX.Y.Z`, `latest` ->
  `origin/main`; `DEPLOY_REF=worktree` ships your working tree instead), streams it over SSH, replaces only the managed
  files in `~/cyanotype`, sets `CYANOTYPE_VERSION`, then pulls, migrates and brings the stack up (and restarts the
  gateway if the Caddy config changed). Registry access for the pull: the workflow is the preferred path (token
  never stored). For `just deploy`, either `export GHCR_TOKEN=<read:packages PAT> GHCR_USER=<you>` (piped over stdin,
  logged out afterwards) or run `docker login ghcr.io` once on the server (step 6). `just bundle [version]` writes the
  tarball without deploying.
- **Manual on the server** (config already in place, no new compose files): `cd ~/cyanotype && dc pull && dc run --rm migrate && dc up -d --wait`
  with `dc` as defined in step 8. There is no git on the server, so compose/Caddy changes arrive only via a deploy.

Migrations run before the new containers start while the old ones still serve, so keep migrations backward
compatible with the previous release (add before you remove).

### Rollback

Pin an older version: `just deploy sha-1a2b3c4` (or edit `CYANOTYPE_VERSION` in `.env.prod`, then
`dc pull && dc up -d`; that keeps the current compose files). From GitHub: Actions -> Deploy -> Run workflow -> `version` = the older tag; the
workflow (and `just deploy`) also ships the compose and Caddy files from the matching commit (or `vX.Y.Z` tag), so an
older version runs with its own configuration. Migrations are not
rolled back: if a release added a migration that the old code cannot live with, restore a database backup
(below) as well.

## Setting up automated deploys

The `Deploy` workflow (`.github/workflows/deploy.yml`) runs on manual dispatch (input: version, default the
`sha-<short>` of the selected ref) and, after a successful `Publish images` run on main, automatically. It
uses the GitHub Environment `dev`, so you can add required reviewers there to approve each deploy.

**CI gate.** Branch protection is not available (private repo, free plan), so a merged red PR would otherwise
deploy. For automatic deploys the job first runs `scripts/wait-for-ci.sh` for the head commit of the `Publish images`
run: it polls the `CI` workflow run for that commit (every 30 s, up to 40 min) and fails the deploy unless it
concluded `success`. Manual runs (workflow_dispatch, including rollbacks) skip the gate: that is an explicit operator
override.

1. **Deploy user with docker access.** The `deploy` user from step 3, in the `docker` group (step 4). Use a
   dedicated account for CI if you prefer separating it from your own login.
2. **Deploy keypair** (a plain SSH keypair, not a GitHub deploy key; GitHub deploy keys are not used and the server
   needs no GitHub access. No passphrase because CI uses it unattended; dedicated to this one purpose). The private key goes
   in the `dev` environment secret `DEPLOY_SSH_KEY`, the public key in the server's `authorized_keys`:

   ```sh
   ssh-keygen -t ed25519 -N '' -C 'cyanotype-deploy' -f ./cyanotype_deploy
   ssh-copy-id -i ./cyanotype_deploy.pub deploy@<origin-ip>   # or append it to ~deploy/.ssh/authorized_keys
   ```

   Paste the private key into the `DEPLOY_SSH_KEY` secret, then delete the local copy
   (`shred -u cyanotype_deploy`).
3. **Pinned host key.** `ssh-keyscan -t ed25519 <origin-ip>` prints the server's host key line. Before
   trusting it, compare its fingerprint (`ssh-keyscan -t ed25519 HOST | ssh-keygen -lf -`) with the one shown
   by the Linode console (Launch LISH Console, then `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` on the
   server). Store the verified line as `DEPLOY_KNOWN_HOSTS`. The workflow uses `StrictHostKeyChecking yes`
   against only that file, never `no`.
4. **GitHub secrets.** Repository -> Settings -> Environments -> New environment `dev` (add required reviewers
   if you want approvals), then add the environment secrets `DEPLOY_HOST` (the **origin IP**, e.g. `<origin-ip>`, or a DNS-only hostname; not the Cloudflare-proxied hostname, because SSH cannot pass through the orange-cloud proxy), `DEPLOY_USER`
   (`deploy`), `DEPLOY_SSH_KEY` and `DEPLOY_KNOWN_HOSTS`. Add `CYANOTYPE_HOSTNAME` (the public hostname; required when `DEPLOY_HOST` is an IP) as an environment
   variable or as a secret; either works. The health check goes through the public hostname and calls
   `https://<hostname>/healthz` and fails the job if it is unhealthy.
5. **Optional: restrict the key with a forced command.** In `~deploy/.ssh/authorized_keys` prefix the key:
   `restrict,command="/home/deploy/deploy-gate.sh" ssh-ed25519 AAAA... cyanotype-deploy`, where the script reads
   `$SSH_ORIGINAL_COMMAND` and only allows `docker login ghcr.io ...`, `docker logout ghcr.io`, and the
   two `bash -c '...' _ <args>` commands (bundle unpack and rollout). This limits what a leaked key can do (`restrict` disables
   forwarding and a pty), but note the deploy script itself runs Docker, so the key stays powerful.

**What a deploy does.** The job checks out the repository (full history and tags), maps the version to a commit,
builds the deploy bundle with `git archive`, and streams it over the pinned SSH connection into `~/cyanotype`.
Only the managed files are replaced (`.env.prod` and `certs/` are never touched).

**Registry authentication without a stored token.** The job pipes its short-lived `GITHUB_TOKEN`
(`packages: read`, expires when the job ends) into `docker login ghcr.io --password-stdin` over SSH, pulls,
migrates, brings the stack up, and always runs `docker logout ghcr.io`. The token is only ever on stdin and
in an environment variable of the runner (GitHub masks it), never on a command line or in a process list.
So no PAT lives on the server; a read-only PAT is needed only for manual deploys that do not pass `GHCR_TOKEN` (step 6). For the token to be
allowed to read the packages, grant this repository access under each package's settings (Manage Actions access).

## Storage integrity check

The worker compares the database with the bucket every night and Admin > Health shows the result (`docs/admin.md`, "Storage
integrity"). Migration 0032 adds `assets.verified_at` (nullable, nothing rewritten, one index built over `assets`) and three small
tables (`integrity_runs`, `integrity_findings`, and a unique index for `admin_tasks`); no job is queued. The first nights read the
oldest never-verified originals, 2 GB a night by default. All of these are optional environment variables of the **worker**:

| Variable | Default | Meaning |
|---|---|---|
| `INTEGRITY_CHECK_ENABLED` | `1` | `0` turns the nightly schedule off. **Run check now** on Admin > Health still works. |
| `INTEGRITY_CHECK_HOUR` | `3` | UTC hour (0 to 23) after which tonight's run is queued. A worker that was down at the hour runs it when it is back. |
| `INTEGRITY_VERIFY_MB` | `2048` | Megabytes of originals re-read per run for the checksum sample; `0` turns the sample off. |
| `INTEGRITY_MAX_MINUTES` | `60` | The sample stops starting new files after this long. |
| `INTEGRITY_MIN_AGE_MINUTES` | `10` | Objects younger than this are not judged (an upload may be registering). |

A run lists the whole of `originals/` and `derived/` (a request per thousand objects, so a few dozen for 2,000 photos) and one HEAD
for each row the listing did not show. It keeps a 16-byte digest per key in memory (about 2 MB for 50,000 photos), streams every
file it hashes, and pauses the sample while uploads are being processed, so it fits the 4 GB host next to the app. If the worker
stops in the middle the next run starts over; the sample's progress is kept in `verified_at`.

## Backups

The `backup` service runs `pg_dump -Fc` nightly (default 03:17 UTC, `BACKUP_AT`), checks that `pg_restore`
can read it, uploads it to `s3://$S3_BUCKET/backups/postgres/cyanotype-<UTC timestamp>.dump`, and keeps the
newest `BACKUP_KEEP` (default 14). It is a small image (Alpine, `pg_dump`, `rclone`; `infra/backup`), using
the same `S3_*` variables as the services and no cloud-specific settings. A failed night is logged
(`backup FAILED`) and the next night tries again; watch for it in the logs.

```sh
just prod-backup-now                        # from your machine (DEPLOY_HOST set); or on the server:
dc exec backup /usr/local/bin/backup.sh now
dc exec backup /usr/local/bin/backup.sh list
```

**The bucket has object versioning turned on.** (Permanently deleted photos are removed version by version by
the assets service itself, see [`library.md`](library.md); the advice below is for database dumps.) Pruning an old dump only adds a delete marker; the old
versions stay and keep using (billed) storage. Add a lifecycle rule on the bucket that expires noncurrent
versions after some days (Linode supports lifecycle rules via the S3 API or a tool such as `s3cmd`), or
purge old versions by hand now and then. Backups cover the database only: originals and derived files are
already in the bucket, and `cyanotype reindex` rebuilds the photo index from them (restoring the newest dump first
gets back users and API keys; per-user daily manifests in the bucket carry names, trash, favorites and albums), so
keep the dumps. See [`recovery.md`](recovery.md) for exactly what comes back and the runbook, and rehearse it:
`just restore-drill` restores a synthetic library both ways on a throwaway local stack, and `scripts/restore-drill.sh --source real`
checks your real dump and bucket read-only (read-only key, see recovery.md).

### Restore

1. Stop everything that writes: `dc stop auth assets worker`.
2. Pick a dump: `dc run --rm backup list` (names sort by time).
3. Restore into the running database (this drops and recreates the objects in the dump):
   `dc run --rm -e CONFIRM=yes backup restore cyanotype-20261012T031700Z.dump` (omit the name for the newest).
4. `dc run --rm migrate` (a no-op if the dump is current).
5. **If the dump is older than the newest uploads, reconcile before starting the stack**: `dc run --rm reindex`
   (dry run), review, `dc run --rm reindex --apply` (or the **Reindex** workflow), then `dc up -d --wait`. The full
   runbook and what can and cannot be recovered: [`recovery.md`](recovery.md).

To rehearse without touching production, restore into a scratch database: create it
(`dc exec postgres createdb -U cyanotype scratch`) and run the restore with
`-e DATABASE_URL=postgres://cyanotype:$POSTGRES_PASSWORD@postgres:5432/scratch`.

If the server is lost: do steps 1-8 on a new Linode (with the same `.env.prod` and bucket), `dc up -d postgres`,
restore as above, then `dc up -d`.

## Datadog

The Agent stays off unless asked for. With `DD_API_KEY` in `.env.prod` (site `us5.datadoghq.com`, env `dev`
unless you set `DD_ENV`):

```sh
dc --profile datadog up -d
```

`just deploy` and the Deploy workflow include the profile when `DD_API_KEY` is set (workflow) or
`DEPLOY_PROFILES=datadog` (just). With the profile on, the worker and assets service also send queue and upload metrics to the Agent's DogStatsD (`datadog-agent:8125` on the compose network; nothing is published on the host), and the Agent collects container CPU/memory/OOM metrics for `cyanotype-*` containers only. The dashboard and monitors in `infra/datadog/` are imported by hand (`docs/observability.md`). Details and the log schema are in `docs/observability.md`. Services emit
`env:<DD_ENV>` and `version:<CYANOTYPE_VERSION>`. Use `DD_ENV=prod` for a future production instance.

## Map (basemap and places)

The map page works without any setup, on a plain background. To get real maps, install a Protomaps basemap once.
Nothing is called from the browser to a third party: tiles come from your own bucket through the assets service
(`GET /assets/tiles/world.pmtiles`, login required), and the label fonts are vendored in the web image.

Why it goes through the service: PMTiles is read with HTTP range requests, and Linode's bucket cannot be given a CORS
policy (see below), so the browser cannot read bucket URLs with `fetch()`. The service relays only the requested bytes
(at most 2 MiB per request, in practice a few KB to a few hundred KB), so it never holds an archive in memory. The
gateway lets the browser cache these responses for a day (`/assets/tiles/*` is exempt from `no-store`).

Run the script **on the server**, in the deploy directory (`~/cyanotype`, where `.env.prod` lives), not on your dev
machine: it reads the bucket settings from `.env.prod`, which exists only there.

```sh
ssh <server>
cd ~/cyanotype
scripts/fetch-basemap.sh                 # the world to zoom 7 -> bucket basemap/world.pmtiles (reads .env.prod)
```

The script downloads the `pmtiles` tool at a pinned version (sha256-checked), extracts the zoom levels you ask for from
the newest daily Protomaps planet build (only the needed byte ranges are fetched, not the ~140 GB planet) and uploads it with
`curl --aws-sigv4`; it needs `curl` 7.75+ and the bucket settings from `.env.prod`. It ships with every deploy. If you must
run it elsewhere, pass the settings with `ENV_FILE=/path/to/env scripts/fetch-basemap.sh` or export `S3_ENDPOINT`,
`S3_BUCKET`, `S3_ACCESS_KEY` and `S3_SECRET_KEY` first. Reload the map; no restart is needed. Remove it again with `scripts/fetch-basemap.sh --remove world`.

| archive | zoom | size | what you see |
|---|---|---|---|
| world, `--maxzoom 6` | 0-6 | 43 MiB | countries, big cities, major roads |
| world, default `--maxzoom 7` | 0-7 | 180 MiB | adds more towns and roads; the map stays usable down to about zoom 9 (tiles are stretched past zoom 7) |
| world, `--maxzoom 8` | 0-8 | about 750 MiB (estimate, about 4x per level) | sharper at region level |

(Sizes of the 2026-10-15 build; Protomaps publishes only the last few daily builds, so the data itself cannot be pinned.
The script picks the newest; `BUILD_DATE=YYYYMMDD` picks another.) Object storage costs the archive's size and
nothing else: no egress to a third party, and a few KB per tile view.

**Optional detail for the places you photograph**: a regional extract with more zoom levels is drawn on top of the
world from zoom 8 on (the world keeps drawing everywhere else):

```sh
scripts/fetch-basemap.sh --detail --bbox=-10,35,30,60 --maxzoom 12   # Europe to zoom 12 -> basemap/detail.pmtiles
scripts/fetch-basemap.sh --detail --bbox=2.0,48.5,2.7,49.0 --maxzoom 14   # one city
```

Size grows about 4x per zoom level and with the area, so start with a city or a country and a low `--maxzoom`
(a 0.7 x 0.5 degree box around Paris to zoom 9 is 2.6 MiB). `--file my.pmtiles --as detail` uploads an archive you made
with the `pmtiles` tool yourself. Only `world.pmtiles` and `detail.pmtiles` are served.

**Places** (city, region and country of each photo) need nothing from you: the GeoNames snapshot is inside the CLI
image and `dc run --rm migrate` (part of every deploy) loads it into Postgres (about 22 MB, a few seconds) the first time
and whenever the image carries a newer snapshot. The worker then fills in the places in the background (a database
lookup per geotagged photo). Place names come from GeoNames, licensed CC BY 4.0, https://www.geonames.org/ ; the map
page credits GeoNames, OpenStreetMap contributors (ODbL) and Protomaps. How both work: `docs/library.md`, "Map and places".

## Text in photos (nothing to install)

Reading text off photos (`docs/library.md`, "Text in photos") needs **nothing from you on deploy**: the model files (31 MB) are baked into the `worker` image, no
service is called, and the worker's memory limit already covers it (`docs/build.md`, "Text in photos (OCR)"). After the upgrade the worker reads every existing photo
in the background, behind uploads and search indexing; `GET /assets/processing` reports its progress (`text`). `WORKER_OCR=0` turns it off, `WORKER_OCR_THREADS` (default
1; 2 reads about a quarter faster) sets its threads. Migration 0023 creates one table and, with it, the `pg_trgm` extension: it ships with Postgres and is a trusted
extension, so the database's owner may create it; if your database role cannot, run `CREATE EXTENSION pg_trgm;` once as a superuser before `dc run --rm migrate`.

## Faces in photos (off by default)

Finding faces in photos and grouping them into people you can name and correct (`docs/faces.md`; a People page in the library's More menu) is **off**. To turn it on set `FACES_ENABLED=1` in
`.env.prod` and redeploy; the models (38 MB, MIT and Apache 2.0, pinned in `models/faces.lock`) are already in the `worker` image, nothing else to
install. Migrations 0029 and 0030 only create empty tables. The worker then scans every existing photo's preview in the background, after uploads, search
indexing and text (about 3 to 5 hours for 50,000 photos on a small VPS at the default `WORKER_FACES_THREADS=1`); `GET /assets/processing` reports its
progress (`faces`). The worker's memory limit already covers it (`docs/faces.md`, "Cost"). It stores a fingerprint of every face in your database, so read
the privacy section of `docs/faces.md` first. Names you give people are stored there too and are not in the recovery manifests. `dc run --rm reindex faces delete` (dry run; add `--apply`) removes all of it again, people and names included; unset `FACES_ENABLED`
and restart the worker first.

**A better recognizer, opt in.** `FACES_RECOGNIZER=arcface-mbf` (14 MB, about twice as fast as the default) or `arcface-r50` (174 MB, most accurate) swaps SFace for an InsightFace ArcFace network
(`docs/faces.md`, "Better recognizers, opt in"). Those weights are licensed for **non-commercial research use only**, so they are never in the images and nothing ships them: set
`FACES_ACCEPT_INSIGHTFACE_LICENSE=1` as well (the `worker` and `assets` services refuse to start without it, and refuse an unknown `FACES_RECOGNIZER`), put both in `.env.prod` and redeploy. The
worker downloads the one you chose from Hugging Face on its first faces job, checks it against the sha256 pinned in `apps/worker/src/face_download.rs` and keeps it in the `faces_models` volume
(`/var/lib/cyanotype/models/faces`, `FACES_DOWNLOAD_DIR`; the volume is empty until you opt in), so the host needs outbound HTTPS to `huggingface.co` and its CDN once. If the download fails the worker logs
an error and tries again later (nothing else waits for it). Migration 0039 only adds two empty indexes. Switching scans every photo again in the background and keeps people, names and corrections;
set `FACES_RECOGNIZER` back (or unset it) to return.

**Small faces, opt in.** `FACES_SMALL_FACES=1` (worker and assets service, default `0`) makes the worker read each original once more, after everything else, and look for faces that are too small for
the 1440 px preview. Read `docs/faces.md`, "Small faces, opt in", first: it costs hours of background CPU for a big library and each job holds about 130 to 220 MB of the worker's memory budget.
Migration 0041 only adds columns. A value that is not a yes or a no stops both services at start. Switching it off stops new work and leaves what it found.

## Dogs and cats in photos (on by default)

Finding the dogs and cats in photos (`docs/pets.md`: a Pets view, the words "dog" and "cat" in a search, a pets filter and smart-album rule) is **on**: it needs nothing from
you. The models (D-FINE-N, 15 MB, and DINOv2-small, 24 MB, both Apache 2.0, pinned in `models/pets.lock`) are already in the `worker` image, and migrations 0036 and 0037 only create empty tables and columns. After an upgrade
the worker's sweep (every 15 minutes) queues every photo that has a search embedding; the job reads the embedding, which is a few microseconds, and only a photo that holds a
dog or a cat is then decoded and given boxes, so the backfill of 50,000 photos takes minutes rather than hours (`docs/pets.md`, "Cost"). `GET /assets/processing` reports its
progress (`pets`). It stores no information about people. `PETS_ENABLED=0` in `.env.prod` turns it off (the assets service and the worker must agree), `WORKER_PETS_THREADS`
(default 1) sets the threads of the detector and the fingerprint model; `dc run --rm reindex pets delete` (dry run; add `--apply`) removes what was found **and every pet the owners named** (switch it off first, or the sweep finds
it again). After the upgrade the sweep also fingerprints the animals already found (a short job each, no detector run) so that named pets can propose photos; pet names and decisions are not in the recovery manifests, like People's (`docs/recovery.md`). It reads SigLIP 2's embeddings, so with `SEARCH_MODEL=clip-b32` it is off (and says so in the logs).

## Search (nothing to install)

Photo search runs on the server with no external service and **needs nothing from you on deploy**: the model files are baked
into the `worker` and `assets` images (the worker carries SigLIP 2's image tower, 63 MB; the assets service its text tower, 283 MB,
and CLIP's text tower, 66 MB, for the transition below), and the compose bundle already has the memory limits (worker 1280m,
**assets 512m** since SigLIP 2's text tower is bigger than CLIP's; the table is in `docs/build.md`, "Semantic search model").

**Deploying the version that switches search from CLIP to SigLIP 2** (an upgrade of a library that already has CLIP vectors):

1. `dc run --rm migrate` applies migration 0013: the vector column takes any dimension, and each model gets its own HNSW index (the
   CLIP index is rebuilt: seconds at 50,000 photos; the SigLIP 2 one starts empty). Nothing is deleted.
2. **Search keeps working, with CLIP, while the library is re-indexed.** The worker's sweep (at start, then every 15 minutes) queues
   every photo for SigLIP 2, behind everything else: uploads and their thumbnails are never delayed (a new upload is embedded
   first), and it uses one CPU thread. SigLIP 2's image tower takes about four times as long per photo as CLIP's (measured: about 7.6 hours for 50,000
   photos on one thread, about 1.5 hours for 10,000; `docs/build.md`). Searches are answered from the CLIP vectors until SigLIP 2 has
   covered **95 %** of a user's photos (`SEARCH_SWITCH_PERCENT`), and the search page says "Re-indexing with the improved search
   model: NN %" with a progress bar meanwhile (`docker compose logs worker | grep "queued photos missing"` shows the sweep,
   `cyanotype.search.model` the share of searches each model answered). The Datadog dashboard's Search section shows the backlog draining.
3. At 95 % SigLIP 2 answers (results get the strong/weaker cut-off, other languages work, "Maui summer 2022" becomes chips); the
   last 5 % are not text results until embedded. When every photo has a SigLIP 2 vector the worker deletes the CLIP vectors (the
   table shrinks again) and the CLIP text tower in the assets image is never loaded again; remove it from the Dockerfile in a later release.
4. Disk: 768-dimension half-precision vectors are 1.5 KB a photo (about 190 MB per 50,000 photos with the index, on top of the CLIP
   vectors until step 3), the nightly dump includes them. Memory: nothing to do, the limits above hold.

**To stay on CLIP** set `SEARCH_MODEL=clip-b32` in `.env.prod` before deploying (and use a worker image that has CLIP's image tower:
`models/clip.lock`); nothing is re-indexed. **To go back** after a deploy, set it back: the CLIP vectors are still there until step 3.

Optional: `WORKER_EMBED_THREADS=2` in `.env.prod` makes the backfill roughly a quarter faster (at the cost of the second
core of a 2 vCPU host, so thumbnails of a simultaneous big import slow down; measured in `docs/build.md`); `WORKER_EMBED=0` turns embedding
off (search then answers 503 for a library without vectors, filters keep working). The images pull the model as layers that
change only when the model does, so later deploys do not download it again.

## Security headers (Content-Security-Policy and friends)

The gateway (not the web container, so the API is covered too and nothing is sent twice) adds these to every response;
the definitions are `infra/caddy/gateway.caddy` and `infra/caddy/csp.caddy`:

| Header | Value |
| --- | --- |
| `Content-Security-Policy` | the web UI (SPA routes, `/static`, `/s/*` share pages): `default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data: <S3 origin>; connect-src 'self'; worker-src 'self'; manifest-src 'self'; frame-src 'none'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'` plus `upgrade-insecure-requests` in production (TLS) |
| `Content-Security-Policy` | `/auth/*`, `/assets/*`, `/cli/*`, `/healthz`: `default-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'` |
| `X-Content-Type-Options` | `nosniff` |
| `Permissions-Policy` | accelerometer, autoplay, bluetooth, camera, display-capture, geolocation, gyroscope, hid, magnetometer, microphone, midi, payment, serial, usb and xr-spatial-tracking all `()` (denied); clipboard-write and fullscreen stay allowed for the app itself |
| `Cross-Origin-Opener-Policy` / `Cross-Origin-Resource-Policy` | `same-origin` |
| `Strict-Transport-Security` | `max-age=31536000` (production only) |
| `Referrer-Policy` | `strict-origin-when-cross-origin`, `no-referrer` on share pages and share API routes (unchanged) |

`X-XSS-Protection` is deliberately not sent. Why each origin is allowed: the bucket for `img-src` because thumbnails and previews are
presigned S3 URLs in `<img>`; nothing else leaves the origin. Downloads are navigations (not `connect-src`), uploads go through the assets
service, the map's PMTiles and glyphs are same-origin (`/assets/tiles`, `/map/fonts`), the upload hasher and MapLibre run as bundled
same-origin workers, and `'wasm-unsafe-eval'` only lets the hasher compile WebAssembly (no `eval`, no inline script, no `'unsafe-inline'`
anywhere: React and MapLibre style through the CSSOM, which `style-src` does not restrict).

| Variable (`.env.prod`) | Default | Meaning |
| --- | --- | --- |
| `CSP_MODE` | `enforce` | `enforce` blocks violations. `report-only` sends `Content-Security-Policy-Report-Only` instead: the browser console lists what would be blocked, nothing breaks. Anything else stops the gateway from starting. |
| `CSP_S3_ORIGIN` | origin of `S3_PUBLIC_ENDPOINT` | Where presigned photo URLs point. **Origin only**: `scheme://host[:port]`, no path, no trailing slash (a trailing `/` would match only the root). With path-style URLs (`S3_FORCE_PATH_STYLE=true`, the Linode default) the endpoint is already right. With virtual-host style (`false`) the host is `<bucket>.<endpoint host>`: set e.g. `https://*.us-ord-10.linodeobjects.com`. |
| `CSP_EXTRA_IMG_SRC` | none | Extra space-separated `img-src` sources, e.g. a CDN in front of the bucket. |
| `CSP_EXTRA_CONNECT_SRC` | none | Extra space-separated `connect-src` sources. |

Enforcement is the default because the policy is tested: `apps/web/e2e/csp-layout.spec.ts` serves the built app with the very policy
from `csp.caddy` and fails on any violation across the library, viewer, search, map, albums, share page, settings and an upload;
`scripts/test-gateway-headers.sh` checks the headers per route. The one thing no test can know is your real bucket host, so after
deploying open the library, a photo, a share link and the map once with the browser console open. If a photo or thumbnail is blocked
("Refused to load the image ... because it violates ... img-src"), fix `CSP_S3_ORIGIN`. To roll out cautiously, set
`CSP_MODE=report-only` first, look at the console, then remove it (or set `enforce`) and run
`docker compose --env-file .env.prod -f docker-compose.yml -f docker-compose.prod.yml up -d gateway`. If anything is blocked in
production, `CSP_MODE=report-only` in `.env.prod` plus that command is the instant escape hatch.

## Known limitation: browser direct uploads and Linode CORS

Browsers cannot PUT file parts straight to the bucket without CORS on the bucket. Linode Object Storage in
us-ord-10 answers `PutBucketCors` with 501 (not implemented), so there is no way to configure CORS there today.
The web UI therefore sends parts through the assets service (`PUT /assets/uploads/{id}/parts/{n}`, at most 3
parts of 16 MiB buffered at once; see "Browser upload" in `docs/import.md`). This is temporary, until the bucket
moves to a CORS-capable region or provider. The gateway forwards these PUTs without a body-size limit (Cloudflare's
free plan allows 100 MB request bodies, 16 MiB parts fit). The CLI and native clients do not need CORS and keep
using presigned URLs.
Downloads through presigned GET URLs in `<img>` tags are not affected by CORS.

## Pre-go-live checklist

- [ ] Cloud Firewall: 80/443 from anywhere (direct mode) or from Cloudflare ranges only (proxied), 22 from your IP only; no other inbound.
- [ ] Cloudflare mode: SSL/TLS Full (strict), Origin CA cert in `certs/` (chmod 600), `CADDY_TLS_MODE=cloudflare-origin`; gateway log `client_ip` is your real IP.
- [ ] `PermitRootLogin no`, `PasswordAuthentication no`; unattended-upgrades active; Docker log rotation set.
- [ ] `.env.prod` is `chmod 600`, not in git, has a generated `POSTGRES_PASSWORD` and a bucket-scoped access key.
- [ ] `REGISTRATION_MODE=invite` (or `first_user` / `closed` after creating your account); verify a second registration without an invite returns 403.
- [ ] DNS resolves to the server; `https://<hostname>/healthz` works with a valid certificate; http redirects to https.
- [ ] Session cookie has `Secure; HttpOnly; SameSite=Lax` (check in browser devtools or `curl -i`).
- [ ] Repeated bad logins return 429 (`for i in $(seq 15); do curl -s -o /dev/null -w '%{http_code}\n' -XPOST -H 'content-type: application/json' -d '{"email":"x@x.x","password":"nope"}' https://HOST/auth/login; done`).
- [ ] `dc ps` shows services healthy; `docker stats` memory is within limits; only 80/443 are published (`ss -ltnp`).
- [ ] Search: `docker stats` after the first search shows `assets` under 512m (about 370 MB resident once the SigLIP 2 text tower has loaded on the first search; the first query after a start takes several seconds while it loads) and, while embedding, `worker` under 1280m; the library page's search says "Re-indexing with the improved search model" (after a model change) or "Still indexing" (first time) until the backfill finishes.
- [ ] A backup ran (`backup list` shows a dump) and a restore into a scratch database was rehearsed; a lifecycle rule handles old object versions.
- [ ] GHCR login is via the deploy workflow (no PAT on the server) or a read-only PAT you can revoke.
- [ ] Datadog: logs arrive with `env:dev` and the right `service` tags (if enabled).
- [ ] Security headers: `curl -sI https://HOST/` shows `Content-Security-Policy` (with your bucket origin in `img-src`); the library, a photo, a share link and the map show no CSP errors in the browser console ("Security headers" above).
- [ ] The CORS limitation is understood (no browser direct uploads yet).
