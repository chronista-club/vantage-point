#!/usr/bin/env bash
# VantagePointIOS を archive し、IPA にして TestFlight へ配る。
#
#   scripts/upload-testflight.sh                 archive → IPA → アップロードして ASC_GROUP に配る
#   scripts/upload-testflight.sh --archive-only  archive まで（App Store Connect には触らない）
#
# 環境変数:
#   ASC_APP_ID    App Store Connect の App ID
#   ASC_GROUP     配布先の TestFlight グループ。空文字ならアップロードだけする
#   BUILD_NUMBER  未指定なら App Store Connect の最大の build 番号 + 1（--archive-only では 1）
set -euo pipefail

APPLE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ASC_APP_ID="${ASC_APP_ID:-6851803501}"
# 「:-」ではなく「-」。空文字を「グループに配らない」の指定として残す。
ASC_GROUP="${ASC_GROUP-mako Internal}"
BUILD_NUMBER="${BUILD_NUMBER:-}"

ARCHIVE_PATH="$APPLE_DIR/build/VantagePoint.xcarchive"
EXPORT_PATH="$APPLE_DIR/build/export"

ARCHIVE_ONLY=false
for arg in "$@"; do
    case "$arg" in
        --archive-only) ARCHIVE_ONLY=true ;;
        *)
            echo "error: 知らない引数です: ${arg}（使えるのは --archive-only）" >&2
            exit 2
            ;;
    esac
done

next_build_number() {
    local builds
    builds="$(asc builds list --app "$ASC_APP_ID" --paginate --output json)" || return 1
    python3 -c '
import json, sys
versions = [b["attributes"]["version"] for b in json.load(sys.stdin)["data"]]
print(max((int(v) for v in versions if v.isdecimal()), default=0) + 1)
' <<<"$builds"
}

# 時間のかかる archive の前に決める（asc の認証や通信の失敗を先に知るため）。
if [[ -z "$BUILD_NUMBER" ]]; then
    if [[ "$ARCHIVE_ONLY" == true ]]; then
        BUILD_NUMBER=1
    else
        BUILD_NUMBER="$(next_build_number)"
    fi
fi
if [[ ! "$BUILD_NUMBER" =~ ^[1-9][0-9]*$ ]]; then
    echo "error: BUILD_NUMBER は正の整数です: $BUILD_NUMBER" >&2
    exit 1
fi
echo "==> build $BUILD_NUMBER"

"$APPLE_DIR/scripts/prepare-apple-deps.sh"
(cd "$APPLE_DIR" && xcodegen generate)

rm -rf "$ARCHIVE_PATH" "$EXPORT_PATH"
xcodebuild archive \
    -project "$APPLE_DIR/VantagePoint.xcodeproj" \
    -scheme VantagePointIOS \
    -configuration Release \
    -destination 'generic/platform=iOS' \
    -archivePath "$ARCHIVE_PATH" \
    -allowProvisioningUpdates \
    CURRENT_PROJECT_VERSION="$BUILD_NUMBER"
echo "==> archive: $ARCHIVE_PATH"

if [[ "$ARCHIVE_ONLY" == true ]]; then exit 0; fi

xcodebuild -exportArchive \
    -archivePath "$ARCHIVE_PATH" \
    -exportPath "$EXPORT_PATH" \
    -exportOptionsPlist "$APPLE_DIR/ExportOptions.plist" \
    -allowProvisioningUpdates

shopt -s nullglob
ipas=("$EXPORT_PATH"/*.ipa)
if [[ ${#ipas[@]} -ne 1 ]]; then
    echo "error: $EXPORT_PATH の .ipa は 1 個のはずが ${#ipas[@]} 個です" >&2
    exit 1
fi
IPA_PATH="${ipas[0]}"

if [[ -n "$ASC_GROUP" ]]; then
    asc publish testflight --app "$ASC_APP_ID" --ipa "$IPA_PATH" --group "$ASC_GROUP" --wait --output json
else
    asc publish testflight --app "$ASC_APP_ID" --ipa "$IPA_PATH" --upload-only --wait --output json
fi
