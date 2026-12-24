#!/usr/bin/env bash
# .deps/creo-ui と .deps/club-unison を用意する。
#
# 解決順: 環境変数（CREO_UI_PATH / CLUB_UNISON_PATH） → 隣の checkout → 固定 commit の clone。
# 隣の checkout は固定 commit と中身が違うことがあるので、違えば知らせる。
# CI や再現ビルドは VP_APPLE_DEPS=pinned で、隣を見ずに固定 commit だけを使う（CI=true でも同じ）。
set -euo pipefail

CREO_UI_REV="5a6e3a5a74783d8771cc520de330b6b30f51d81b"
CLUB_UNISON_REV="a0f4e929317c38b82ba52f96b9acffb909c05945"

APPLE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REPO_ROOT="$(cd "$APPLE_DIR/../.." && pwd)"
DEPS="$APPLE_DIR/.deps"
MODE="${VP_APPLE_DEPS:-auto}"
if [[ "${CI:-}" == "true" && -z "${VP_APPLE_DEPS:-}" ]]; then MODE=pinned; fi
case "$MODE" in auto | pinned) ;; *)
    echo "error: VP_APPLE_DEPS は auto か pinned です: $MODE" >&2
    exit 1
    ;;
esac

# worktree（.vp/lanes/<slug>）からでも、本体 repo の隣を探せるようにする。
siblings_dir() {
    local common
    common="$(git -C "$REPO_ROOT" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" || return 1
    (cd "$common/../.." && pwd)
}

clone_pinned() {
    local url="$1" rev="$2" dest="$3"
    if [[ -d "$dest/.git" && "$(git -C "$dest" rev-parse HEAD 2>/dev/null)" == "$rev" ]]; then return 0; fi
    rm -rf "$dest"
    git init -q "$dest"
    git -C "$dest" remote add origin "$url"
    git -C "$dest" fetch -q --depth 1 origin "$rev"
    git -C "$dest" checkout -q --detach FETCH_HEAD
}

resolve() {
    local name="$1" override="$2" rev="$3" link="$DEPS/$1" src="" base=""
    if [[ -n "$override" ]]; then
        [[ -f "$override/Package.swift" ]] || { echo "error: $override に Package.swift がありません" >&2; exit 1; }
        src="$(cd "$override" && pwd)"
    elif [[ "$MODE" == auto ]] && base="$(siblings_dir)" && [[ -f "$base/$name/Package.swift" ]]; then
        src="$base/$name"
    fi

    if [[ -n "$src" ]]; then
        # 前回 clone した実体があれば退かす（symlink の作成先が中に入るのを防ぐ）。
        if [[ -d "$link" && ! -L "$link" ]]; then rm -rf "$link"; fi
        ln -sfn "$src" "$link"
        echo "==> $name -> $src"
        local head
        head="$(git -C "$src" rev-parse HEAD 2>/dev/null || echo unknown)"
        if [[ "$head" != "$rev" ]]; then
            echo "note: $name の checkout ($head) は固定 commit ($rev) と違います" >&2
        fi
    else
        if [[ -L "$link" ]]; then rm "$link"; fi
        clone_pinned "https://github.com/chronista-club/$name.git" "$rev" "$link"
        echo "==> $name @ $rev (clone)"
    fi
}

mkdir -p "$DEPS"
resolve creo-ui "${CREO_UI_PATH:-}" "$CREO_UI_REV"
resolve club-unison "${CLUB_UNISON_PATH:-}" "$CLUB_UNISON_REV"
