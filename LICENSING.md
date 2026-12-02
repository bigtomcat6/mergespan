# Licensing

Copyright (C) 2026 bigtomcat

MergeSpan is free software: you can redistribute it and/or modify it under the
terms of the GNU Affero General Public License, version 3 only, as published by
the Free Software Foundation (SPDX identifier: `AGPL-3.0-only`). The full text
is in [LICENSE](LICENSE).

MergeSpan is distributed in the hope that it will be useful, but WITHOUT ANY
WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A
PARTICULAR PURPOSE. See the GNU Affero General Public License for more details.

This applies to every file in this repository unless its path or content is
listed under Exceptions below.

## Documentation and website content

Documentation in `docs/` and the public website in `site/` are content. Their
text, Markdown, HTML, CSS, images and other graphics are licensed under the
Creative Commons Attribution 4.0 International license (SPDX identifier:
`CC-BY-4.0`; <https://creativecommons.org/licenses/by/4.0/>).

Illustrative code snippets within that documentation and website content are
licensed under `0BSD` so readers can copy them freely
(<https://opensource.org/license/0BSD>).

Repository tooling and scripts are software and remain `AGPL-3.0-only` under
the root license. This includes new site build and link-check scripts, site
JavaScript, and any script stored under `docs/` or `site/`.

Third-party code, images, fonts and other assets keep their own licenses and
are not relicensed by this section. Existing code and guides are not relicensed
either: moving or copying an existing file into `docs/` or `site/` does not
change its license, and no file outside these paths changes license. The
dashboard under `web/**` remains `AGPL-3.0-only`.

## Exceptions

Files meant to be copied into other repositories, such as workflow templates,
configuration examples and agent skills, are released under a permissive
license so that copying them carries no copyleft obligation. Documentation and
website content use the content licenses described above. Each such path is
added to this table in the same change that adds the files.

| Path | License | Reason |
| --- | --- | --- |
| Illustrative code snippets in `docs/**` and `site/**` | `0BSD` | Examples within documentation and website content, meant to be copied freely into other projects. |
| `docs/**`, `site/**` (documentation and website content) | `CC-BY-4.0` | Documentation and public website text, Markdown, HTML, CSS, images and graphics meant to be read and shared. Scripts remain `AGPL-3.0-only`, illustrative code snippets are `0BSD`, and third-party assets keep their own licenses. |
| `examples/mergespan.toml` | `0BSD` | Target-repository configuration example meant to be copied into another repository. |
| `deploy/**` | `0BSD` | systemd unit, native config example, distroless Dockerfile and deployment README meant to be copied onto an operator's host. |
| `skills/**` | `0BSD` | Agent skills meant to be copied or linked into repositories that use MergeSpan. |

## Contributions

External code contributions are not accepted yet; issues are welcome. A
contributor license agreement will be published before that changes.
