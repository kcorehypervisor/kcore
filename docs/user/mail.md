# Mail server

A `MailServer` turns one kcoreOS node into a mail host. It runs Stalwart for
SMTP, submission, IMAP, JMAP and ManageSieve, with spam filtering. nginx
terminates HTTPS with a Let's Encrypt certificate and proxies the web admin
and JMAP to Stalwart on loopback. Stalwart reads the same certificate for
STARTTLS.

Run mail on a node that has its own public IP and a matching PTR record, not
on a hypervisor that also runs the rest of the cluster.

Domains, accounts, aliases and DKIM keys live in Stalwart's database. They
survive a rebuild. The resource only owns the Nix settings: hostname, ACME,
ports and the admin secret path.

## Apply

```bash
kctl mail plan -f mx.yaml
kctl apply -f mx.yaml
# or write the secret separately:
kctl mail secret set --name mx -f /path/to/admin-secret
kctl get mail-server mx
```

Start from [`examples/mail/server.yaml`](../../examples/mail/server.yaml). Put
the admin password (or a SHA-512 crypt / bcrypt / Argon2 hash) in
`adminSecretFile` next to `kind`, or pass it with `kctl mail secret set`. Do
not commit the secret. Turn `acme.staging` on until the certificate issues,
then set it to `false` and apply again.

```yaml
kind: MailServer
metadata:
  name: mx
spec:
  node: node-a
  hostname: mail.example.com
  extraHostnames:
    - autoconfig.example.com
    - mta-sts.example.com
  acme:
    email: postmaster@example.com
    staging: true
  httpPort: 8080
  manageSieve: false
```

Terraform uses `kcore_mail_server` with a JSON `spec` and a sensitive
`admin_secret`. Changing `node` is refused; delete the resource and create it
again.

## Ports

Stalwart listens on 25, 465, 587 and 993. ManageSieve on 4190 is off unless
you set `manageSieve: true`. nginx listens on 80 and 443 for the certificate
and the web admin. Loopback 8080 is never opened in the firewall.

## After apply

1. Confirm outbound port 25 is open and the PTR of every address points at
   `hostname`.
2. Open `https://<hostname>/` as `admin` with the secret you set.
3. Create the domain and its DKIM keys in the web admin. Publish MX, SPF,
   DKIM and DMARC, then create accounts.
