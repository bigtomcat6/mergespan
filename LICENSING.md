# Licensing

Copyright (C) 2026 bigtomcat

MergeSpan is free software: you can redistribute it and/or modify it under the
terms of the GNU Affero General Public License, version 3 only, as published by
the Free Software Foundation (SPDX identifier: `AGPL-3.0-only`). The full text
is in [LICENSE](LICENSE).

MergeSpan is distributed in the hope that it will be useful, but WITHOUT ANY
WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A
PARTICULAR PURPOSE. See the GNU Affero General Public License for more details.

This applies to every file in this repository unless its path is listed under
Exceptions below.

## Exceptions

Files meant to be copied into other repositories, such as workflow templates,
configuration examples and agent skills, are released under a permissive
license so that copying them carries no copyleft obligation. Each such path is
added to this table in the same change that adds the files.

| Path | License | Reason |
| --- | --- | --- |
| `examples/mergespan.toml` | `0BSD` | Target-repository configuration example meant to be copied into another repository. |
| `deploy/**` | `0BSD` | systemd unit, native config example, distroless Dockerfile and deployment README meant to be copied onto an operator's host. |
| `skills/**` | `0BSD` | Agent skills meant to be copied or linked into repositories that use MergeSpan. |

## Contributions

External code contributions are not accepted yet; issues are welcome. A
contributor license agreement will be published before that changes.
