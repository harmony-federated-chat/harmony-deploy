<!--
SPDX-FileCopyrightText: 2026 Harmony contributors
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# harmony-deploy

Deployment of a Harmony server: the server, its web client, PostgreSQL and the identity provider
([Pocket ID](https://pocket-id.org)). Part of the [harmony-federated-chat](https://github.com/harmony-federated-chat) organisation.

> **Not production-ready.** Today this repository holds only the compose file of the development stack as a
> starting point. It has no TLS termination, no backups, no upgrade path and no hardening. The one-command
> deployment (bundled identity provider and TLS) is roadmap item D1 and will grow here.

## Contents

- `compose.yaml`: server, PostgreSQL, Pocket ID. It uses the server image `HARMONY_IMAGE`, by default
  `ghcr.io/harmony-federated-chat/harmony-server:main`, which the
  [harmony](https://github.com/harmony-federated-chat/harmony) repository's CI publishes on every push
  to main and nightly. While the packages are private, `podman login ghcr.io` first. For a local build,
  run `make image` in a harmony checkout (with [harmony-web](https://github.com/harmony-federated-chat/harmony-web)
  next to it) and set `HARMONY_IMAGE=localhost/harmony-server:dev`.
- `.env.example`: copy to `.env`; set the three REQUIRED secrets (`POSTGRES_PASSWORD`, `POCKET_ID_ENCRYPTION_KEY`,
  `POCKET_ID_API_KEY`), the domain and the administrator's email.

```sh
cp .env.example .env     # edit it
podman compose up -d     # or: docker compose up -d
podman compose logs harmony | grep "ADMIN SETUP"    # one-time link to register the admin's passkey
```

Configuration options of the server: `docs/configuration.md` in the harmony repository. The two-server federation
test stack (`make fed-up`) also lives there, not here.

## Other repositories

[harmony](https://github.com/harmony-federated-chat/harmony),
[harmony-spec](https://github.com/harmony-federated-chat/harmony-spec),
[harmony-desktop](https://github.com/harmony-federated-chat/harmony-desktop),
[harmony-web](https://github.com/harmony-federated-chat/harmony-web),
[harmony-design](https://github.com/harmony-federated-chat/harmony-design).

Licence: AGPL-3.0-or-later (compose file), Apache-2.0 OR MIT (the rest); see `LICENSES/`.
