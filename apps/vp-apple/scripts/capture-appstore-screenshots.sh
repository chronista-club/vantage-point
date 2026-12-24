#!/usr/bin/env bash
# App Store 用のスクリーンショットを、Demo World から iPhone と iPad で 4 枚ずつ撮る。
#
#   scripts/capture-appstore-screenshots.sh
#
# 出力: build/screenshots/{iphone,ipad}/01-worlds.png 〜 04-board.png
# 手元で検証するだけで、App Store Connect には触らない。
# 専用の Simulator を作り、終わったら消す（手元の Simulator の状態を写し込まず、ほかの作業ともぶつからない）。
set -euo pipefail

APPLE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="$APPLE_DIR/build/screenshots"
SHOTS=(01-worlds 02-cockpit-card 03-cockpit-chat 04-board)

# 自分で作った Simulator だけを消す。
UDIDS=()
cleanup() {
    local udid
    for udid in ${UDIDS[@]+"${UDIDS[@]}"}; do
        xcrun simctl shutdown "$udid" >/dev/null 2>&1 || true
        xcrun simctl delete "$udid" || true
    done
}
trap cleanup EXIT

# 名前の候補を順に見て、使える中で最も新しい iOS の「機種 ID / runtime ID」を返す。
resolve_device() {
    xcrun simctl list runtimes --json | python3 -c '
import json, sys
runtimes = [r for r in json.load(sys.stdin)["runtimes"] if r["isAvailable"] and r.get("platform") == "iOS"]
runtimes.sort(key=lambda r: [int(n) for n in r["version"].split(".")], reverse=True)
for name in sys.argv[1:]:
    for runtime in runtimes:
        for device in runtime["supportedDeviceTypes"]:
            if device["name"] == name:
                print(device["identifier"], runtime["identifier"])
                sys.exit()
sys.exit("error: 使える Simulator がありません: " + " / ".join(sys.argv[1:]))
' "$@"
}

# prepare <出力名> <機種の候補…>
prepare() {
    local kind="$1" resolved device runtime udid
    shift
    resolved="$(resolve_device "$@")"
    read -r device runtime <<<"$resolved"
    echo "==> $kind: $device / $runtime"
    rm -rf "${OUT:?}/$kind"
    mkdir -p "$OUT/$kind"
    udid="$(xcrun simctl create "vp-appstore-$kind" "$device" "$runtime")"
    UDIDS+=("$udid")
    xcrun simctl boot "$udid"
}

# verify <出力名> <asc の device type>
verify() {
    local shot
    for shot in "${SHOTS[@]}"; do
        [[ -s "$OUT/$1/$shot.png" ]] || { echo "error: $OUT/$1/$shot.png がありません" >&2; exit 1; }
    done
    asc screenshots validate --path "$OUT/$1" --device-type "$2" --output table
}

"$APPLE_DIR/scripts/prepare-apple-deps.sh"
(cd "$APPLE_DIR" && xcodegen generate)

prepare iphone "iPhone 17 Pro Max" "iPhone 16 Pro Max" "iPhone 18 Pro Max"
prepare ipad "iPad Pro 13-inch (M5)" "iPad Pro 13-inch (M4)" "iPad Air 13-inch (M4)"

destinations=()
for udid in "${UDIDS[@]}"; do
    xcrun simctl bootstatus "$udid" >/dev/null
    xcrun simctl status_bar "$udid" override --time 9:41 --dataNetwork wifi --wifiMode active --wifiBars 3 \
        --cellularMode active --cellularBars 4 --batteryState charged --batteryLevel 100
    destinations+=(-destination "platform=iOS Simulator,id=$udid")
done

# 行き先が 2 つあると、xcodebuild は 1 回の build で同時に走らせる。
# TEST_RUNNER_ を付けた環境変数は、外した名前でテストに届く。
TEST_RUNNER_VP_CAPTURE_SCREENSHOTS=1 TEST_RUNNER_VP_SCREENSHOT_OUT_DIR="$OUT" xcodebuild test \
    -quiet \
    -project "$APPLE_DIR/VantagePoint.xcodeproj" \
    -scheme VantagePointIOS \
    "${destinations[@]}" \
    -only-testing:VantagePointIOSUITests/AppStoreScreenshotTests

verify iphone IPHONE_67
verify ipad IPAD_PRO_3GEN_129
echo "==> $OUT"
