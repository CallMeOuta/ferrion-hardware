<!-- SPDX-License-Identifier: GPL-2.0-only -->
# Vendored Crates

Crates kept in this directory stay byte-exact copies of their pinned upstream commits (except where a later FerrionOS commit documents a patch).

## `redox-scheme`

- Source: `https://gitlab.redox-os.org/redox-os/redox-scheme.git`
- Commit: `3514d5696fb8cbbe7d517d37d3074d7cd5cfdded`
- Upstream git tree: `43c904b2f82e85b3689da03054af248b8cffe87c`
- Patched git tree: `5b717ba98c077cc235fa6a28f220bbf64ee79225` (allow-list `CallerCtx` decoder in `src/scheme.rs`, matching FerrionOS `components/base/vendor/redox-scheme`)
- License: MIT (`vendor/redox-scheme/LICENSE`, sha256 `8d073a6a80d1ef2d2fc2bc6c809aa221161bf1906c76d4aeef55fd2b999d9413`)
