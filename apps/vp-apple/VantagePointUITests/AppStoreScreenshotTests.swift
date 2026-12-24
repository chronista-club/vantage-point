import ImageIO
import UniformTypeIdentifiers
import XCTest

/// App Store に載せる画面を撮る。scripts/capture-appstore-screenshots.sh からだけ動かす。
final class AppStoreScreenshotTests: XCTestCase {
    @MainActor
    func testCaptureScreenshots() throws {
        let env = ProcessInfo.processInfo.environment
        try XCTSkipUnless(env["VP_CAPTURE_SCREENSHOTS"] == "1", "VP_CAPTURE_SCREENSHOTS=1 の時だけ撮る")
        let out = URL(filePath: try XCTUnwrap(env["VP_SCREENSHOT_OUT_DIR"]), directoryHint: .isDirectory)
            .appending(path: UIDevice.current.userInterfaceIdiom == .pad ? "ipad" : "iphone")
        continueAfterFailure = false
        XCUIDevice.shared.orientation = .portrait
        let app = XCUIApplication()
        app.launchArguments = ["-AppleLanguages", "(ja)", "-AppleLocale", "ja_JP"]
        app.launch()

        let demo = app.buttons["open-demo"]
        XCTAssertTrue(demo.waitForExistence(timeout: 15))
        try snap("01-worlds", to: out)

        demo.tap()
        let lane = app.buttons.matching(NSPredicate(format: "label CONTAINS 'couch-cockpit' AND label CONTAINS '返事待ち'")).firstMatch
        XCTAssertTrue(lane.waitForExistence(timeout: 10))
        lane.tap()
        let option = app.buttons.matching(NSPredicate(format: "label BEGINSWITH '設計図を先に'")).firstMatch
        XCTAssertTrue(option.waitForExistence(timeout: 10))
        option.tap()
        XCTAssertTrue(app.buttons["回答する"].isEnabled)
        try snap("02-cockpit-card", to: out)

        app.buttons.matching(NSPredicate(format: "label CONTAINS 'vantage-point lead'")).firstMatch.tap()
        XCTAssertTrue(app.buttons["activity-group"].firstMatch.waitForExistence(timeout: 10))
        try snap("03-cockpit-chat", to: out)

        app.buttons["open-board"].tap()
        XCTAssertTrue(app.webViews.staticTexts["片手で回す操作画面"].waitForExistence(timeout: 15))
        // 半分の高さだと設計図の下が切れるので、広げる。
        let title = app.navigationBars["操作画面の設計図"], before = title.frame.minY
        title.coordinate(withNormalizedOffset: CGVector(dx: 0.3, dy: 0.5))
            .press(forDuration: 0.1, thenDragTo: app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.05)))
        let expanded = expectation(for: NSPredicate { _, _ in MainActor.assumeIsolated { title.frame.minY < before - 50 } }, evaluatedWith: nil)
        wait(for: [expanded], timeout: 5)
        try snap("04-board", to: out)
    }

    /// App Store は透過情報のある PNG を受け取らないので、不透明に描き直す。
    @MainActor
    private func snap(_ name: String, to directory: URL) throws {
        // 画面の切り替わりが終わるのを待つ。
        Thread.sleep(forTimeInterval: 1.5)
        let image = try XCTUnwrap(XCUIScreen.main.screenshot().image.cgImage)
        let context = try XCTUnwrap(CGContext(
            data: nil, width: image.width, height: image.height, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue))
        context.draw(image, in: CGRect(x: 0, y: 0, width: image.width, height: image.height))
        let url = directory.appending(path: "\(name).png")
        let file = try XCTUnwrap(CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil))
        CGImageDestinationAddImage(file, try XCTUnwrap(context.makeImage()), nil)
        XCTAssertTrue(CGImageDestinationFinalize(file))
    }
}
