---
description: "Self-host Hot Dev on your own infrastructure manually or with the AWS and Google Cloud OpenTofu stacks."
---

# Self-Hosting

You can run the full Hot platform on your own infrastructure: the API (`hot api`), dashboard (`hot app`), event worker (`hot worker`), task worker (`hot task-worker`), and scheduler (`hot scheduler`), backed by PostgreSQL (or SQLite for single-node setups) and Redis/Valkey for multi-replica deployments.

## Deployment Paths

### AWS and Google Cloud OpenTofu Stacks (Preview)

The `hot` repository includes OpenTofu stacks under [`infra/`](https://github.com/hot-dev/hot/tree/main/infra) for deploying Hot on AWS and Google Cloud. They support both **single-machine** and **scalable** presets with:

- Client-side encrypted OpenTofu state and isolated deploy identities (`infra/opentofu/bootstrap/`)
- Private VPC networking (new or existing) with no public VM addresses or SSH ingress
- Managed or existing PostgreSQL and Valkey, plus local, S3, or GCS storage for builds and files
- Signed release manifests, a host deploy agent (`hot_agent.py`), and `selfhost.py` for operations
- Ubuntu 24.04 Packer host images with Kata Containers on QEMU for isolated [Hot Box](/docs/box) execution

> **Development preview:** The AWS and Google Cloud OpenTofu stacks are currently an unqualified development foundation (`acknowledge_unqualified = true`) validated with mock providers and stubbed cloud CLIs while real-account qualification is underway. Do not use them for production deployments yet. See [`infra/README.md`](https://github.com/hot-dev/hot/blob/main/infra/README.md) and its [Real-account qualification](https://github.com/hot-dev/hot/blob/main/infra/README.md#real-account-qualification) checklist for current status and usage.

### Manual Service Deployment

To run Hot services directly on your own VMs, containers, or orchestrator:

1. Generate service configuration templates with [`hot conf generate`](/docs/configuration#creating-a-configuration-file):

```bash
hot conf generate api          # API server
hot conf generate app          # App dashboard
hot conf generate worker       # Event worker
hot conf generate task-worker  # Task and Hot Box worker
hot conf generate scheduler    # Scheduler
```

2. Set production environment variables on deployed services:
   - `HOT_ENV=production`
   - `HOT_PRODUCT_EXPERIENCE=self-host`
   - `HOT_APP_SESSION_SECRET` (shared across all `hot app` replicas)
3. Provision PostgreSQL with separate schema-owner and restricted runtime logins, then run `hot db migrate` with `HOT_DB_MIGRATION_URI`. See [Self-Hosted PostgreSQL](/docs/configuration/postgres).
4. Create the first administrator account with `hot admin bootstrap`. See [Accounts and Sign-Up](/docs/configuration/accounts).

## Self-Hosting Guides

| Guide | What it covers |
|-------|----------------|
| [Configuration Reference](/docs/configuration) | `hot.hot` settings, Redis/Valkey, multi-replica state, worker tuning, and secrets from files |
| [Self-Hosted PostgreSQL](/docs/configuration/postgres) | Schema owner, restricted runtime login, row-level security, connection pooling, and migrations |
| [Storage](/docs/configuration/storage) | Local disk, AWS S3, and Google Cloud Storage for builds, files, and spilled blobs |
| [Accounts and Sign-Up](/docs/configuration/accounts) | `self-host` experience, `hot admin bootstrap`, invite/open signup, Google and GitHub OAuth |
| [Email](/docs/configuration/email) | SMTP delivery for invitations, verification, and alert emails |
| [Outbound Network Access](/docs/configuration/network) | Private-address blocking, allowlists/denylists, egress proxies, and private container registries |
| [Containers (Hot Box)](/docs/box) | Docker vs. Kata/containerd task workers, image registries, and resource budgets |
| [Custom Domains](/docs/domains#self-hosted-installations) | `domain.mode` behavior (open source builds ship no domain provider) |
| [Migrations and Upgrades](/docs/migrations) | Version-by-version upgrade notes and self-hosted checklists |
